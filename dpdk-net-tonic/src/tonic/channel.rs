//! `!Send` gRPC channel backed by a persistent HTTP/2 connection.
//!
//! [`DpdkGrpcChannel`] dials DPDK TCP and delegates to [`http_local::tonic::Channel`],
//! implementing `tower::Service<Request<tonic::body::Body>>` and satisfying tonic's
//! [`GrpcService`](tonic::client::GrpcService) trait via blanket impl.
//!
//! Use this instead of `tonic::transport::Channel`, which requires `Send`.

use std::task::{Context, Poll};

use dpdk_net::runtime::ReactorHandle;
use dpdk_net_util::{Connection, Error, ResponseFuture};
use http::Uri;
use http_local::tonic::{Channel, ChannelError, validate_endpoint};
use tower::Service;

/// A `!Send` gRPC channel backed by a persistent HTTP/2 connection
/// over dpdk-net transport.
///
/// Implements `tower::Service<Request<tonic::body::Body>>`, which satisfies
/// `tonic::client::GrpcService` via blanket impl.
///
/// Not `Clone` — create one channel per tonic client instance.
pub struct DpdkGrpcChannel {
    inner: Channel,
}

impl DpdkGrpcChannel {
    /// Connect to a gRPC server over dpdk-net.
    ///
    /// The URI must have scheme (`http`), host (an IP address), and port.
    /// Example: `http://192.168.1.1:50051`
    ///
    /// Establishes a TCP connection and completes the HTTP/2 handshake
    /// using [`LocalExecutor`](dpdk_net_util::LocalExecutor) (no `Send` required).
    ///
    /// Uses an ephemeral local port (`0`) and default buffer sizes
    /// (4096 bytes rx/tx).
    pub async fn connect(reactor: &ReactorHandle, uri: Uri) -> Result<Self, Error> {
        Self::connect_with(reactor, uri, 0, 4096, 4096).await
    }

    /// Connect with explicit local port and buffer sizes.
    ///
    /// See [`connect`](Self::connect) for URI format requirements.
    pub async fn connect_with(
        reactor: &ReactorHandle,
        uri: Uri,
        local_port: u16,
        rx_buffer: usize,
        tx_buffer: usize,
    ) -> Result<Self, Error> {
        validate_endpoint(&uri).map_err(endpoint_error)?;
        if uri.scheme() != Some(&http::uri::Scheme::HTTP) {
            return Err(Error::InvalidEndpoint(
                "DPDK local gRPC dialing supports cleartext http only",
            ));
        }
        let addr: smoltcp::wire::IpAddress = uri
            .host()
            .ok_or(Error::MissingHost)?
            .parse()
            .map_err(|_| Error::InvalidEndpoint("URI host must be an IP address"))?;
        let port = uri
            .port_u16()
            .ok_or(Error::InvalidEndpoint("URI must have a valid port"))?;
        let conn = Connection::http2(reactor, addr, port, local_port, rx_buffer, tx_buffer).await?;
        Ok(Self {
            inner: Channel::new(conn.into_inner(), uri).map_err(endpoint_error)?,
        })
    }

    /// Check if the underlying HTTP/2 connection is still usable.
    pub fn is_ready(&self) -> bool {
        self.inner.is_ready()
    }
}

impl Service<http::Request<tonic::body::Body>> for DpdkGrpcChannel {
    type Response = http::Response<hyper::body::Incoming>;
    type Error = Error;
    type Future = ResponseFuture;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner
            .poll_ready(cx)
            .map(|result| result.map_err(Error::from))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        self.inner.call(request).into()
    }
}

fn endpoint_error(error: ChannelError) -> Error {
    match error {
        ChannelError::InvalidEndpoint(reason) => Error::InvalidEndpoint(reason),
        ChannelError::Http2Required => Error::InvalidEndpoint("gRPC requires HTTP/2"),
    }
}
