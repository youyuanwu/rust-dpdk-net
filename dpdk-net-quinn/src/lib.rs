//! Quinn/QUIC integration for dpdk-net.
//!
//! Provides [`DpdkQuinnRuntime`] — a Quinn [`Runtime`](quinn::Runtime) backed
//! by DPDK via the OS thread bridge, and [`DpdkQuinnSocket`] — a Quinn
//! [`AsyncUdpSocket`](quinn::AsyncUdpSocket) adapter over bridge UDP sockets.
//!
//! # Example
//!
//! Register bridge workers on running DPDK lcores first. Call this helper on a
//! timer-enabled Tokio runtime, passing `Some(tls)` for a server or `None` for a
//! client. Configure client TLS on the returned endpoint before connecting.
//!
//! ```no_run
//! use dpdk_net_quinn::DpdkQuinnRuntime;
//! use dpdk_net_util::{BridgeError, DpdkBridge};
//!
//! async fn endpoint(
//!     bridge: DpdkBridge,
//!     server: Option<quinn::ServerConfig>,
//!     port: u16,
//! ) -> Result<quinn::Endpoint, BridgeError> {
//!     bridge.wait_ready().await;
//!     DpdkQuinnRuntime::new(bridge)
//!         .endpoint(quinn::EndpointConfig::default(), server, port)
//!         .await
//! }
//! ```

mod runtime;
mod socket;

pub use runtime::DpdkQuinnRuntime;
pub use socket::{DpdkQuinnSocket, DpdkUdpPoller};
