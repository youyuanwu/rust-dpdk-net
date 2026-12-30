use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_io::{AsyncRead, AsyncWrite};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::client::conn::http1;
#[cfg(feature = "http2")]
use hyper::client::conn::http2;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use tokio_util::compat::FuturesAsyncReadCompatExt;

use crate::BoxError;
#[cfg(feature = "http2")]
use crate::LocalExecutor;

/// HTTP protocol used by a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpVersion {
    /// Use an HTTP/1.1 connection.
    Http1,
    /// Use an HTTP/2 connection with multiplexed streams.
    #[cfg(feature = "http2")]
    Http2,
}

/// An HTTP handshake or request error, independent of transport setup.
#[derive(Debug)]
pub enum Error {
    /// The HTTP handshake failed on the supplied transport.
    Handshake(hyper::Error),
    /// Hyper could not dispatch the request or receive its response.
    Request(hyper::Error),
    /// Building the request URI failed.
    InvalidUri(http::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Handshake(error) => write!(f, "HTTP handshake error: {error}"),
            Self::Request(error) => write!(f, "HTTP request error: {error}"),
            Self::InvalidUri(error) => write!(f, "invalid HTTP request URI: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Handshake(error) | Self::Request(error) => Some(error),
            Self::InvalidUri(error) => Some(error),
        }
    }
}

type BoxBody = Pin<Box<dyn hyper::body::Body<Data = Bytes, Error = BoxError>>>;

enum ConnectionSender {
    Http1(http1::SendRequest<BoxBody>),
    #[cfg(feature = "http2")]
    Http2(http2::SendRequest<BoxBody>),
}

/// A persistent HTTP connection, driven automatically by a Tokio local task.
///
/// Handles and response bodies follow Hyper's lifetime semantics. Dropping this
/// handle does not explicitly abort its driver. In HTTP/2, outstanding response
/// streams can keep the transport alive. Driver failures are logged; transport
/// release is asynchronous, with no explicit close or forced-abort API.
pub struct Connection {
    sender: ConnectionSender,
}

/// An owned response future that permits concurrent HTTP/2 requests.
pub struct ResponseFuture {
    inner: Pin<Box<dyn Future<Output = Result<Response<Incoming>, Error>>>>,
}

impl ResponseFuture {
    /// Return an adapter error through the normal owned response-future API.
    pub fn from_error(error: Error) -> Self {
        Self {
            inner: Box::pin(async move { Err(error) }),
        }
    }
}

impl Future for ResponseFuture {
    type Output = Result<Response<Incoming>, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.inner.as_mut().poll(cx)
    }
}

impl Connection {
    /// Handshake HTTP/1.1 over already-connected I/O in a Tokio local-task context.
    pub async fn http1<T>(io: T) -> Result<Self, Error>
    where
        T: AsyncRead + AsyncWrite + Unpin + 'static,
    {
        let (sender, connection) = http1::handshake(TokioIo::new(io.compat()))
            .await
            .map_err(Error::Handshake)?;
        spawn_driver(connection);
        Ok(Self {
            sender: ConnectionSender::Http1(sender),
        })
    }

    /// Handshake HTTP/2 over already-connected I/O in a Tokio local-task context.
    #[cfg(feature = "http2")]
    pub async fn http2<T>(io: T) -> Result<Self, Error>
    where
        T: AsyncRead + AsyncWrite + Unpin + 'static,
    {
        let (sender, connection) = http2::handshake(LocalExecutor, TokioIo::new(io.compat()))
            .await
            .map_err(Error::Handshake)?;
        spawn_driver(connection);
        Ok(Self {
            sender: ConnectionSender::Http2(sender),
        })
    }

    /// Dispatch a request eagerly without borrowing the connection in its future.
    ///
    /// Bodies and response futures do not have to implement `Send`.
    pub fn send_request<B>(&mut self, request: Request<B>) -> ResponseFuture
    where
        B: hyper::body::Body<Data = Bytes> + 'static,
        B::Error: Into<BoxError>,
    {
        let request = request.map(|body| -> BoxBody {
            Box::pin(body.map_err(|error| -> BoxError { error.into() }))
        });
        let inner: Pin<Box<dyn Future<Output = Result<Response<Incoming>, Error>>>> =
            match &mut self.sender {
                ConnectionSender::Http1(sender) => {
                    let future = sender.send_request(request);
                    Box::pin(async move { future.await.map_err(Error::Request) })
                }
                #[cfg(feature = "http2")]
                ConnectionSender::Http2(sender) => {
                    let future = sender.send_request(request);
                    Box::pin(async move { future.await.map_err(Error::Request) })
                }
            };
        ResponseFuture { inner }
    }

    /// Whether the sender is currently ready to dispatch a request.
    pub fn is_ready(&self) -> bool {
        match &self.sender {
            ConnectionSender::Http1(sender) => sender.is_ready(),
            #[cfg(feature = "http2")]
            ConnectionSender::Http2(sender) => sender.is_ready(),
        }
    }

    /// Poll the sender's readiness, registering a waker when it is not ready.
    pub fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match &mut self.sender {
            ConnectionSender::Http1(sender) => sender.poll_ready(cx),
            #[cfg(feature = "http2")]
            ConnectionSender::Http2(sender) => sender.poll_ready(cx),
        }
        .map(|result| result.map_err(Error::Request))
    }

    /// Return the protocol selected when the connection was opened.
    pub fn version(&self) -> HttpVersion {
        match &self.sender {
            ConnectionSender::Http1(_) => HttpVersion::Http1,
            #[cfg(feature = "http2")]
            ConnectionSender::Http2(_) => HttpVersion::Http2,
        }
    }
}

fn spawn_driver(connection: impl Future<Output = Result<(), hyper::Error>> + 'static) {
    tokio::task::spawn_local(async move {
        if let Err(error) = connection.await {
            tracing::error!(error = ?error, "HTTP connection error");
        }
    });
}
