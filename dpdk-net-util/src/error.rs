use std::fmt;

/// Error type for dpdk-net-util operations.
#[derive(Debug)]
pub enum Error {
    /// TCP connection failed.
    Connect(dpdk_net::socket::ConnectError),
    /// The TCP connection was refused or timed out.
    ConnectionFailed,
    /// HTTP handshake failed.
    Handshake(hyper::Error),
    /// Sending a request failed.
    Request(hyper::Error),
    /// Missing host in request URI.
    MissingHost,
    /// The connection is closed or not ready.
    ConnectionNotReady,
    /// Invalid endpoint configuration.
    InvalidEndpoint(&'static str),
    /// Constructing a request URI failed.
    InvalidUri(http::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Connect(e) => write!(f, "TCP connect error: {e}"),
            Error::ConnectionFailed => write!(f, "TCP connection failed"),
            Error::Handshake(e) => write!(f, "HTTP handshake error: {e}"),
            Error::Request(e) => write!(f, "HTTP request error: {e}"),
            Error::MissingHost => write!(f, "missing host in request URI"),
            Error::ConnectionNotReady => write!(f, "connection is closed or not ready"),
            Error::InvalidEndpoint(reason) => write!(f, "invalid endpoint: {reason}"),
            Error::InvalidUri(error) => write!(f, "invalid request URI: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Connect(e) => Some(e),
            Error::Handshake(e) | Error::Request(e) => Some(e),
            Error::InvalidUri(error) => Some(error),
            _ => None,
        }
    }
}

impl From<dpdk_net::socket::ConnectError> for Error {
    fn from(e: dpdk_net::socket::ConnectError) -> Self {
        Error::Connect(e)
    }
}

impl From<http_local::Error> for Error {
    fn from(error: http_local::Error) -> Self {
        match error {
            http_local::Error::Handshake(error) => Self::Handshake(error),
            http_local::Error::Request(error) => Self::Request(error),
            http_local::Error::InvalidUri(error) => Self::InvalidUri(error),
        }
    }
}
