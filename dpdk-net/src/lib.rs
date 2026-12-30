//! Async TCP/UDP networking over DPDK and smoltcp.
//!
//! Sockets are worker-local. Drive their reactor on the owning thread with
//! [`runtime::Reactor::run`] for busy polling or [`runtime::NetworkPoller`]
//! for a choice of busy, interrupt-assisted or adaptive polling.
//!
//! # Examples
//!
//! ## Server
//!
//! Accept a connection inside a running DPDK worker:
//!
//! ```no_run
//! use dpdk_net::runtime::ReactorHandle;
//! use dpdk_net::socket::{ListenError, TcpListener, TcpStream};
//!
//! async fn accept(reactor: &ReactorHandle) -> Result<TcpStream, ListenError> {
//!     let mut listener = TcpListener::bind(reactor, 8080, 4096, 4096)?;
//!     listener.accept().await
//! }
//! ```
//!
//! ## Client
//!
//! Connect on a single-queue reactor and wait for the TCP handshake:
//!
//! ```no_run
//! use dpdk_net::{runtime::ReactorHandle, socket::TcpStream};
//! use smoltcp::wire::IpAddress;
//!
//! async fn connect(reactor: &ReactorHandle) -> std::io::Result<TcpStream> {
//!     let stream = TcpStream::connect(reactor, IpAddress::v4(10, 0, 0, 1), 8080, 0, 4096, 4096)?;
//!     stream.wait_connected().await.map_err(|()| std::io::Error::other("TCP connect failed"))?;
//!     Ok(stream)
//! }
//! ```

/// Low-level DPDK resource wrappers and error handling.
pub mod api;
pub mod device;
pub mod runtime;
pub mod socket;

/// A boxed error type for dpdk-net operations.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A Result type using BoxError.
pub type Result<T> = std::result::Result<T, BoxError>;
