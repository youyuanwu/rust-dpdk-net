use std::fmt;
use std::future::Future;

use bytes::Bytes;
use futures_io::{AsyncRead, AsyncWrite};
use hyper::body::Incoming;
use hyper::header::{HOST, HeaderValue, InvalidHeaderValue};
use hyper::{Request, Response, Uri};

use crate::{BoxError, Connection, Error, HttpVersion};

/// A backend dialing failure or a protocol-layer failure.
#[derive(Debug)]
pub enum ClientError<E> {
    /// The caller's connector could not establish the transport.
    Connect(E),
    /// HTTP negotiation or request processing failed.
    Http(Error),
    /// The request URI does not identify a destination host.
    MissingAuthority,
    /// The URI contains user information, which the client does not forward.
    UnsupportedUserInfo,
    /// The URI authority cannot be used as an HTTP Host header.
    InvalidHost(InvalidHeaderValue),
}

impl<E: fmt::Display> fmt::Display for ClientError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(error) => write!(f, "transport connect error: {error}"),
            Self::Http(error) => error.fmt(f),
            Self::MissingAuthority => write!(f, "request URI must have a scheme and authority"),
            Self::UnsupportedUserInfo => write!(f, "request URI user information is not supported"),
            Self::InvalidHost(error) => write!(f, "invalid Host header: {error}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for ClientError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect(error) => Some(error),
            Self::Http(error) => Some(error),
            Self::MissingAuthority | Self::UnsupportedUserInfo => None,
            Self::InvalidHost(error) => Some(error),
        }
    }
}

/// A local HTTP client using a backend-supplied `Fn(Uri) -> Future` connector.
///
/// The connector and its futures may be `!Send`. It owns dialing, address
/// resolution and any transport-specific configuration. This initial client
/// does not pool connections; use [`Self::connect`] for persistent connections.
pub struct Client<C> {
    connector: C,
    version: HttpVersion,
}

impl<C> Client<C> {
    /// Build an HTTP/1.1 client using the supplied URI-to-transport connector.
    pub fn new(connector: C) -> Self {
        Self {
            connector,
            version: HttpVersion::Http1,
        }
    }

    /// Choose the HTTP protocol for subsequent connection handshakes.
    pub fn http_version(mut self, version: HttpVersion) -> Self {
        self.version = version;
        self
    }

    /// Dial and handshake a persistent connection.
    pub async fn connect<T, F, E>(&self, uri: Uri) -> Result<Connection, ClientError<E>>
    where
        C: Fn(Uri) -> F,
        F: Future<Output = Result<T, E>>,
        T: AsyncRead + AsyncWrite + Unpin + 'static,
    {
        let io = (self.connector)(uri).await.map_err(ClientError::Connect)?;
        match self.version {
            HttpVersion::Http1 => Connection::http1(io).await.map_err(ClientError::Http),
            #[cfg(feature = "http2")]
            HttpVersion::Http2 => Connection::http2(io).await.map_err(ClientError::Http),
        }
    }

    /// Send an absolute-URI request using a new connection, preserving body streaming.
    pub async fn request<B, T, F, E>(
        &self,
        mut request: Request<B>,
    ) -> Result<Response<Incoming>, ClientError<E>>
    where
        C: Fn(Uri) -> F,
        F: Future<Output = Result<T, E>>,
        T: AsyncRead + AsyncWrite + Unpin + 'static,
        B: hyper::body::Body<Data = Bytes> + 'static,
        B::Error: Into<BoxError>,
    {
        let uri = request.uri().clone();
        let authority = uri.authority().ok_or(ClientError::MissingAuthority)?;
        if uri.scheme().is_none() {
            return Err(ClientError::MissingAuthority);
        }
        if authority.as_str().contains('@') {
            return Err(ClientError::UnsupportedUserInfo);
        }
        let mut connection = self.connect(uri.clone()).await?;
        if self.version == HttpVersion::Http1 {
            if !request.headers().contains_key(HOST) {
                let host =
                    HeaderValue::from_str(authority.as_str()).map_err(ClientError::InvalidHost)?;
                request.headers_mut().insert(HOST, host);
            }
            *request.uri_mut() = uri
                .path_and_query()
                .cloned()
                .unwrap_or_else(|| http::uri::PathAndQuery::from_static("/"))
                .into();
        }
        connection
            .send_request(request)
            .await
            .map_err(ClientError::Http)
    }
}
