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

#![cfg_attr(
    feature = "http1",
    doc = r#"
# Client

Pass connected futures-I/O from your backend while a Tokio runtime is running:

```no_run
use bytes::Bytes;
use futures_io::{AsyncRead, AsyncWrite};
use http_body_util::Empty;
use http_local::{BoxError, Connection};
use hyper::Request;

async fn get(io: impl AsyncRead + AsyncWrite + Unpin + 'static) -> Result<(), BoxError> {
    tokio::task::LocalSet::new().run_until(async move {
        let mut connection = Connection::http1(io).await?;
        let request = Request::get("/")
            .header("Host", "example.test")
            .body(Empty::<Bytes>::new())?;
        let response = connection.send_request(request).await?;
        println!("Status: {}", response.status());
        Ok(())
    }).await
}
```
"#
)]
#![cfg_attr(
    feature = "axum",
    doc = r#"
# Server (`axum` feature)

Pass your backend's incoming connection stream while a Tokio runtime is running.

```no_run
use axum::{Router, routing::get};
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};
use http_local::ServeError;

async fn serve<T, E>(incoming: impl Stream<Item = Result<T, E>>) -> Result<(), ServeError<E>>
where
    T: AsyncRead + AsyncWrite + Unpin + 'static,
    E: 'static,
{
    let app = Router::new().route("/", get(|| async { "Hello from http-local!" }));
    tokio::task::LocalSet::new().run_until(async {
        http_local::axum::serve(incoming, app).await
    }).await
}
```
"#
)]

mod executor;
pub use executor::LocalExecutor;

/// The error bound required by hyper for bodies and services.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[cfg(all(feature = "axum", feature = "http1"))]
pub mod axum;
/// One-shot requests and reusable connections over a caller-supplied transport.
#[cfg(feature = "http1")]
pub mod client;
/// Worker-local HTTP handshakes, request dispatch and response futures.
#[cfg(feature = "http1")]
pub mod connection;
/// Serve incoming connections on a local executor with optional graceful shutdown.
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
