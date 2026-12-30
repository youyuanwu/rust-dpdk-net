//! Application utilities and HTTP clients for DPDK networks.
//!
//! Provides [`DpdkApp`], HTTP/1.1 and HTTP/2 clients, pooling and OS-thread bridges.
//! Local sockets and clients are `!Send`; bridge handles are `Send + Sync`.
//!
//! # Examples
//!
//! ## Application runner
//!
//! Initialize EAL first, then run a greeting server. Replace the network settings
//! with your deployment's values.
//!
//! ```no_run
//! use dpdk_net::socket::TcpListener;
//! use dpdk_net_util::DpdkApp;
//! use smoltcp::wire::Ipv4Address;
//!
//! fn run() {
//!     DpdkApp::new()
//!         .eth_dev(0)
//!         .ip(Ipv4Address::new(10, 0, 0, 10))
//!         .gateway(Ipv4Address::new(10, 0, 0, 1))
//!         .run(|ctx| async move {
//!             let mut listener = TcpListener::bind(&ctx.reactor, 8080, 4096, 4096)
//!                 .expect("TCP bind failed");
//!             loop {
//!                 let stream = listener.accept().await.expect("TCP accept failed");
//!                 stream.send(b"Hello from DPDK!\n").await.expect("TCP send failed");
//!                 stream.close().await.expect("TCP close failed");
//!             }
//!         });
//! }
//! ```
//!
//! ## HTTP client
//!
//! Run this HTTP request inside a Tokio `LocalSet` with a polling, single-queue
//! DPDK reactor. The example also uses `http-body-util` for an empty request body.
//!
//! ```no_run
//! use bytes::Bytes;
//! use dpdk_net::runtime::ReactorHandle;
//! use dpdk_net_util::DpdkHttpClient;
//! use http_body_util::Empty;
//! use smoltcp::wire::IpAddress;
//!
//! async fn get(reactor: &ReactorHandle) -> Result<(), Box<dyn std::error::Error>> {
//!     let client = DpdkHttpClient::new(reactor.clone());
//!     let mut connection = client.connect(IpAddress::v4(10, 0, 0, 1), 8080, 0).await?;
//!     let request = hyper::Request::get("/")
//!         .header("Host", "10.0.0.1:8080")
//!         .body(Empty::<Bytes>::new())?;
//!     let response = connection.send_request(request).await?;
//!     println!("Status: {}", response.status());
//!     Ok(())
//! }
//! ```

pub mod app;
pub mod bridge;
/// HTTP clients bound to a worker's reactor.
pub mod client;
pub mod connect;
/// HTTP/1.1 and HTTP/2 connections and their response futures.
pub mod connection;
pub mod context;
/// Transport and protocol errors returned by the HTTP adapters.
pub mod error;
/// Local task executor for Hyper connections on a DPDK worker.
pub mod executor;
/// Reuse ready HTTP connections by destination IP address and port.
pub mod pool;
mod tokio;

pub use app::{ArpQueue, DeviceProfile, DpdkApp, PollMode, RssProfile};
pub use bridge::{BridgeError, BridgeTcpListener, BridgeTcpStream, BridgeWorkers, DpdkBridge};
pub use client::{ClientConfig, DpdkHttpClient};
pub use connect::{http1_connect, http2_connect};
pub use connection::{Connection, HttpVersion, ResponseFuture};
pub use context::WorkerContext;
pub use error::Error;
pub use executor::LocalExecutor;
pub use pool::ConnectionPool;
pub use tokio::{TokioFdNotifier, TokioRuntime};
