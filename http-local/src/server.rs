use std::fmt;
use std::future::{Future, IntoFuture, Pending, pending};
use std::marker::PhantomData;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};
use futures_util::StreamExt;
use hyper::body::{Body, Incoming};
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
#[cfg(feature = "http2")]
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use tokio::sync::watch;
use tokio::task::{JoinError, JoinSet};
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tower_service::Service;

use crate::BoxError;
#[cfg(feature = "http2")]
use crate::LocalExecutor;

/// An accept failure, task failure or explicitly configured drain timeout.
#[derive(Debug)]
pub enum ServeError<E> {
    /// The incoming stream reported an error accepting a connection.
    Accept(E),
    /// A connection task panicked or was cancelled.
    Task(JoinError),
    /// The graceful shutdown deadline expired before all connections drained.
    ShutdownTimeout {
        /// Connection tasks still tracked when the deadline expired, before cancellation.
        remaining: usize,
    },
}

impl<E: fmt::Display> fmt::Display for ServeError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accept(error) => write!(f, "accept error: {error}"),
            Self::Task(error) => write!(f, "HTTP server task error: {error}"),
            Self::ShutdownTimeout { remaining } => {
                write!(f, "HTTP shutdown timed out with {remaining} connection(s)")
            }
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for ServeError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Accept(error) => Some(error),
            Self::Task(error) => Some(error),
            Self::ShutdownTimeout { .. } => None,
        }
    }
}

/// Serve a cloneable Tower service over an incoming stream of connection results.
///
/// Accept errors are terminal; backends can retry recoverable errors before
/// yielding them. Incoming EOF and graceful shutdown stop acceptance and drain
/// existing connections. Like axum, there is no default connection cap or drain
/// deadline. The returned server must run in a Tokio local-task context.
pub fn serve<'a, I, S>(incoming: I, service: S) -> Serve<'a, I, S> {
    Serve {
        incoming,
        service,
        shutdown: pending(),
        shutdown_timeout: None,
        http1_half_close: false,
        lifetime: PhantomData,
    }
}

/// A local server builder, awaited to accept and drive HTTP connections.
///
/// Dropping its running future aborts its owned connection tasks. Normal
/// shutdown joins them. HTTP connection errors are logged and isolated;
/// panicking connection tasks and accept errors stop the server.
#[must_use = "servers must be awaited to run"]
pub struct Serve<'a, I, S, F = Pending<()>> {
    incoming: I,
    service: S,
    shutdown: F,
    shutdown_timeout: Option<Duration>,
    http1_half_close: bool,
    lifetime: PhantomData<&'a ()>,
}

impl<'a, I, S, F> Serve<'a, I, S, F> {
    /// Stop accepting new connections when the signal resolves and drain the active ones.
    pub fn with_graceful_shutdown<G>(self, shutdown: G) -> Serve<'a, I, S, G>
    where
        G: Future<Output = ()>,
    {
        Serve {
            incoming: self.incoming,
            service: self.service,
            shutdown,
            shutdown_timeout: self.shutdown_timeout,
            http1_half_close: self.http1_half_close,
            lifetime: PhantomData,
        }
    }

    /// Bound draining after shutdown or incoming EOF, then cancel and join tasks.
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = Some(timeout);
        self
    }

    /// Allow HTTP/1 responses after the peer closes its write half.
    pub fn http1_half_close(mut self, enabled: bool) -> Self {
        self.http1_half_close = enabled;
        self
    }
}

impl<'a, I, S, F, T, E, B> IntoFuture for Serve<'a, I, S, F>
where
    I: Stream<Item = Result<T, E>> + 'a,
    S: Service<Request<Incoming>, Response = Response<B>> + Clone + 'static,
    S::Future: 'static,
    S::Error: Into<BoxError>,
    F: Future<Output = ()> + 'a,
    T: AsyncRead + AsyncWrite + Unpin + 'static,
    E: 'a,
    B: Body<Data = Bytes> + 'static,
    B::Error: Into<BoxError>,
{
    type Output = Result<(), ServeError<E>>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let mut incoming = Box::pin(self.incoming);
            let shutdown = self.shutdown;
            tokio::pin!(shutdown);
            let (signal, receiver) = watch::channel(false);
            let mut connections = JoinSet::new();
            let mut conn_id = 0u64;

            let outcome = loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown => break Ok(()),
                    result = connections.join_next(), if !connections.is_empty() => {
                        if let Some(Err(error)) = result {
                            break Err(ServeError::Task(error));
                        }
                    }
                    next = incoming.next() => {
                        match next {
                            Some(Ok(io)) => {
                                let id = conn_id;
                                conn_id = conn_id.wrapping_add(1);
                                tracing::debug!(conn_id = id, "Connection accepted");
                                let service = self.service.clone();
                                let mut receiver = receiver.clone();
                                connections.spawn_local(async move {
                                    let shutdown = async move {
                                        if !*receiver.borrow() {
                                            // A dropped sender also ends connection servicing.
                                            let _ = receiver.changed().await;
                                        }
                                    };
                                    let result = run_connection(
                                        io, service, shutdown, self.http1_half_close,
                                    ).await;
                                    match result {
                                        Ok(()) => tracing::debug!(conn_id = id, "Connection closed"),
                                        Err(error) => tracing::debug!(
                                            conn_id = id, error = %error, "Connection error"
                                        ),
                                    }
                                });
                            }
                            Some(Err(error)) => break Err(ServeError::Accept(error)),
                            None => break Ok(()),
                        }
                    }
                }
            };
            drop(incoming);

            if outcome.is_err() {
                connections.abort_all();
                if let Err(error) = join_connections(&mut connections, true).await {
                    tracing::error!(error = %error, "HTTP task failed during cancellation");
                }
                return outcome;
            }

            signal.send_replace(true);
            if let Some(timeout) = self.shutdown_timeout {
                match tokio::time::timeout(timeout, join_connections(&mut connections, false)).await
                {
                    Ok(result) => result.map_err(ServeError::Task),
                    Err(_) => {
                        let remaining = connections.len();
                        connections.abort_all();
                        if let Err(error) = join_connections(&mut connections, true).await {
                            tracing::error!(error = %error, "HTTP task failed during cancellation");
                        }
                        Err(ServeError::ShutdownTimeout { remaining })
                    }
                }
            } else {
                join_connections(&mut connections, false)
                    .await
                    .map_err(ServeError::Task)
            }
        })
    }
}

async fn join_connections(
    connections: &mut JoinSet<()>,
    mut cancelling: bool,
) -> Result<(), JoinError> {
    let mut failure = None;
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            if cancelling && error.is_cancelled() {
                continue;
            }
            tracing::error!(error = %error, "HTTP server task failed");
            if failure.is_none() {
                failure = Some(error);
                connections.abort_all();
                cancelling = true;
            }
        }
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Drive one connection without imposing server-wide task ownership.
///
/// This low-level entry point supports adapters with their own accept/task
/// lifecycle. Prefer [`serve`] for tracked connections and graceful shutdown.
pub async fn serve_connection<T, S, B>(io: T, service: S) -> Result<(), BoxError>
where
    T: AsyncRead + AsyncWrite + Unpin + 'static,
    S: Service<Request<Incoming>, Response = Response<B>> + Clone + 'static,
    S::Future: 'static,
    S::Error: Into<BoxError>,
    B: Body<Data = Bytes> + 'static,
    B::Error: Into<BoxError>,
{
    run_connection(io, service, pending(), false).await
}

async fn run_connection<T, S, B>(
    io: T,
    service: S,
    shutdown: impl Future<Output = ()>,
    half_close: bool,
) -> Result<(), BoxError>
where
    T: AsyncRead + AsyncWrite + Unpin + 'static,
    S: Service<Request<Incoming>, Response = Response<B>> + Clone + 'static,
    S::Future: 'static,
    S::Error: Into<BoxError>,
    B: Body<Data = Bytes> + 'static,
    B::Error: Into<BoxError>,
{
    let io = TokioIo::new(io.compat());
    let service = TowerToHyperService::new(service);
    #[cfg(feature = "http2")]
    let mut builder = Builder::new(LocalExecutor);
    #[cfg(feature = "http2")]
    builder.http1().half_close(half_close);
    #[cfg(not(feature = "http2"))]
    let mut builder = hyper::server::conn::http1::Builder::new();
    #[cfg(not(feature = "http2"))]
    builder.half_close(half_close);

    let connection = builder.serve_connection(io, service);
    tokio::pin!(connection);
    tokio::pin!(shutdown);
    let result = tokio::select! {
        result = &mut connection => result,
        _ = &mut shutdown => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    #[cfg(feature = "http2")]
    {
        result
    }
    #[cfg(not(feature = "http2"))]
    {
        result.map_err(Into::into)
    }
}
