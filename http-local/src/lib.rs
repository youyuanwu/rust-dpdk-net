//! HTTP clients and servers for local-task, potentially `!Send` transports.
//!
//! Run handshakes, clients and servers inside a Tokio [`tokio::task::LocalSet`].
//! Transports implement `futures_io::AsyncRead` and `futures_io::AsyncWrite`;
//! dialing, accepting and reactor ownership remain the backend's responsibility.
//!
//! HTTP/1.1 is enabled by default. The `http2` feature adds HTTP/2 and server
//! protocol detection. The `axum` feature adds a Router-specific serving entry
//! point. The `tonic` feature adds local gRPC channels and serving. No DPDK or
//! other native packet-I/O library is required.

mod executor;
pub use executor::LocalExecutor;

/// The error bound required by hyper for bodies and services.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[cfg(all(feature = "axum", feature = "http1"))]
pub mod axum;
#[cfg(feature = "http1")]
pub mod client;
#[cfg(feature = "http1")]
pub mod connection;
#[cfg(feature = "http1")]
pub mod server;
#[cfg(feature = "tonic")]
pub mod tonic;

#[cfg(feature = "http1")]
pub use client::{Client, ClientError};
#[cfg(feature = "http1")]
pub use connection::{Connection, Error, HttpVersion, ResponseFuture};
#[cfg(feature = "http1")]
pub use server::{Serve, ServeError, serve, serve_connection};
