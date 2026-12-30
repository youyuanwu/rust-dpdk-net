//! Local gRPC adapters for tonic, without its native `Send` transport.
//!
//! Tonic's own generated service, handler and message bounds are unchanged.
//! Dialing and TLS remain the transport backend's responsibility.

use std::fmt;
use std::task::{Context, Poll};

use ::axum::Router;
use ::tonic::body::Body;
use ::tonic::service::Routes;
use http::uri::{Authority, Scheme};
use http::{Request, Response, Uri};
use hyper::body::Incoming;
use tower_service::Service;

use crate::{Connection, Error, HttpVersion, ResponseFuture, Serve};

/// Serve tonic routes over backend-supplied incoming connection results.
///
/// Uses the same tracked local tasks and graceful-shutdown policy as
/// [`crate::serve`]. Incoming EOF also initiates graceful shutdown.
pub fn serve<'a, I>(incoming: I, routes: Routes) -> Serve<'a, I, Router> {
    crate::serve(incoming, routes.into_axum_router())
}

/// An invalid gRPC endpoint or a connection with the wrong HTTP protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelError {
    /// The URI cannot serve as a gRPC request origin.
    InvalidEndpoint(&'static str),
    /// The supplied connection uses a protocol other than HTTP/2.
    Http2Required,
}

impl fmt::Display for ChannelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEndpoint(reason) => write!(f, "invalid gRPC endpoint: {reason}"),
            Self::Http2Required => write!(f, "gRPC requires an HTTP/2 connection"),
        }
    }
}

impl std::error::Error for ChannelError {}

/// Validate an endpoint before a backend starts dialing.
///
/// The endpoint must use `http` or `https`, have a host, and contain no user
/// information. A backend using `https` must supply TLS-connected I/O.
pub fn validate_endpoint(endpoint: &Uri) -> Result<(), ChannelError> {
    origin(endpoint).map(|_| ())
}

/// A worker-local tonic channel over an already-handshaken HTTP/2 connection.
///
/// Implements tonic's `GrpcService` through its Tower service blanket impl.
/// The connection, request futures and generated client need not be `Send`.
/// Like the existing DPDK channel, this channel is not `Clone`.
/// Dropping it follows the shared connection's Hyper-like lifetime behavior;
/// outstanding response streams may keep the transport alive.
pub struct Channel {
    connection: Connection,
    scheme: Scheme,
    authority: Authority,
}

impl Channel {
    /// Bind a validated request origin to an HTTP/2 connection.
    ///
    /// This does not dial, perform TLS, or create another connection driver.
    pub fn new(connection: Connection, endpoint: Uri) -> Result<Self, ChannelError> {
        if connection.version() != HttpVersion::Http2 {
            return Err(ChannelError::Http2Required);
        }
        let (scheme, authority) = origin(&endpoint)?;
        Ok(Self {
            connection,
            scheme,
            authority,
        })
    }

    /// Whether the underlying HTTP/2 connection is ready to dispatch a request.
    pub fn is_ready(&self) -> bool {
        self.connection.is_ready()
    }
}

impl Service<Request<Body>> for Channel {
    type Response = Response<Incoming>;
    type Error = Error;
    type Future = ResponseFuture;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.connection.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<Body>) -> Self::Future {
        if request.uri().scheme().is_none() || request.uri().authority().is_none() {
            let path = request
                .uri()
                .path_and_query()
                .cloned()
                .unwrap_or_else(|| http::uri::PathAndQuery::from_static("/"));
            let uri = Uri::builder()
                .scheme(self.scheme.clone())
                .authority(self.authority.clone())
                .path_and_query(path)
                .build();
            match uri {
                Ok(uri) => *request.uri_mut() = uri,
                Err(error) => return ResponseFuture::from_error(Error::InvalidUri(error)),
            }
        }
        self.connection.send_request(request)
    }
}

fn origin(endpoint: &Uri) -> Result<(Scheme, Authority), ChannelError> {
    let scheme = endpoint
        .scheme()
        .ok_or(ChannelError::InvalidEndpoint("URI must have a scheme"))?;
    if scheme != &Scheme::HTTP && scheme != &Scheme::HTTPS {
        return Err(ChannelError::InvalidEndpoint("unsupported URI scheme"));
    }
    let authority = endpoint
        .authority()
        .ok_or(ChannelError::InvalidEndpoint("URI must have authority"))?;
    if authority.host().is_empty() {
        return Err(ChannelError::InvalidEndpoint("URI must have a host"));
    }
    if authority.as_str().contains('@') {
        return Err(ChannelError::InvalidEndpoint(
            "URI user information is not supported",
        ));
    }
    Ok((scheme.clone(), authority.clone()))
}
