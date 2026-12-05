use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use hyper::body::Incoming;
use hyper::{Request, Response};

use dpdk_net::runtime::ReactorHandle;
use dpdk_net::socket::TcpStream;
use smoltcp::wire::IpAddress;

use crate::error::Error;
pub use http_local::HttpVersion;

/// A persistent HTTP connection over a DPDK TCP stream.
///
/// Wraps hyper's low-level `SendRequest` handle. Each connection holds
/// an open TCP stream and can be used for multiple requests.
///
/// # Note
/// This type is `!Send` because the underlying DPDK TCP stream uses `Rc`.
/// All usage must be on a single lcore via `spawn_local`.
pub struct Connection {
    inner: http_local::Connection,
}

/// Future returned by [`Connection::send_request`].
///
/// This is an owned (`'static`) future — it does not borrow the
/// `Connection`. The request is dispatched eagerly when `send_request`
/// is called; this future only awaits the response.
pub struct ResponseFuture {
    inner: http_local::ResponseFuture,
}

impl From<http_local::ResponseFuture> for ResponseFuture {
    fn from(inner: http_local::ResponseFuture) -> Self {
        Self { inner }
    }
}

impl Future for ResponseFuture {
    type Output = Result<Response<Incoming>, Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.inner)
            .poll(cx)
            .map(|result| result.map_err(Error::from))
    }
}

impl Connection {
    /// Create a new HTTP/1.1 connection.
    ///
    /// The connection driver future is spawned onto the local task set
    /// via `spawn_local`.
    pub async fn http1(
        reactor: &ReactorHandle,
        addr: IpAddress,
        port: u16,
        local_port: u16,
        rx_buffer: usize,
        tx_buffer: usize,
    ) -> Result<Self, Error> {
        let io = Self::connect_tcp(reactor, addr, port, local_port, rx_buffer, tx_buffer).await?;
        Ok(Self {
            inner: http_local::Connection::http1(io).await?,
        })
    }

    /// Create a new HTTP/2 connection.
    ///
    /// Uses [`crate::LocalExecutor`] for hyper's background tasks since the
    /// stream is `!Send`.
    pub async fn http2(
        reactor: &ReactorHandle,
        addr: IpAddress,
        port: u16,
        local_port: u16,
        rx_buffer: usize,
        tx_buffer: usize,
    ) -> Result<Self, Error> {
        let io = Self::connect_tcp(reactor, addr, port, local_port, rx_buffer, tx_buffer).await?;
        Ok(Self {
            inner: http_local::Connection::http2(io).await?,
        })
    }

    /// Send a request over this connection.
    ///
    /// The request is dispatched eagerly and the returned [`ResponseFuture`]
    /// is an owned (`'static`) future that does not borrow the connection.
    /// This means the connection can be reused for another request while the
    /// response is still being awaited (HTTP/2 multiplexing).
    pub fn send_request<B>(&mut self, request: Request<B>) -> ResponseFuture
    where
        B: hyper::body::Body<Data = Bytes> + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        self.inner.send_request(request).into()
    }

    /// Check if the connection is still usable for sending requests.
    pub fn is_ready(&self) -> bool {
        self.inner.is_ready()
    }

    /// Returns the HTTP version of this connection.
    pub fn version(&self) -> HttpVersion {
        self.inner.version()
    }

    /// Transfer the handshaken HTTP connection to a transport-neutral adapter.
    pub fn into_inner(self) -> http_local::Connection {
        self.inner
    }

    /// Establish a DPDK TCP connection and wrap it for hyper.
    async fn connect_tcp(
        reactor: &ReactorHandle,
        addr: IpAddress,
        port: u16,
        local_port: u16,
        rx_buffer: usize,
        tx_buffer: usize,
    ) -> Result<TcpStream, Error> {
        let stream = TcpStream::connect(reactor, addr, port, local_port, rx_buffer, tx_buffer)?;
        stream
            .wait_connected()
            .await
            .map_err(|()| Error::ConnectionFailed)?;
        Ok(stream)
    }
}
