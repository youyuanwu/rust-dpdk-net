//! TCP and UDP bridges for OS threads.
//!
//! Each lcore runs a local bridge worker. Native sockets stay on their
//! owning lcore; other threads use channels to exchange data with them.
//!
//! # Usage
//!
//! Initialize EAL with one lcore for this example. Keep the application
//! callback alive until the client finishes, then join the client thread.
//!
//! ```no_run
//! use dpdk_net_util::{DpdkApp, DpdkBridge};
//! use smoltcp::wire::{IpAddress, Ipv4Address};
//! use tokio_util::sync::CancellationToken;
//!
//! let (bridge, bridge_workers) = DpdkBridge::pair();
//! let done = CancellationToken::new();
//! let guard = done.clone().drop_guard();
//!
//! let client = std::thread::spawn(move || {
//!     let _guard = guard;
//!     let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
//!     rt.block_on(async {
//!         bridge.wait_ready().await;
//!         let stream = bridge.connect(IpAddress::v4(10, 0, 0, 2), 8080).await.unwrap();
//!         // Use the stream with futures_io::AsyncRead + AsyncWrite here.
//!         drop(stream);
//!     });
//! });
//!
//! DpdkApp::new()
//!     .ip(Ipv4Address::new(10, 0, 0, 10))
//!     .gateway(Ipv4Address::new(10, 0, 0, 1))
//!     .run(move |ctx| {
//!         bridge_workers.spawn(&ctx.reactor);
//!         done.clone().cancelled_owned()
//!     });
//! client.join().unwrap();
//! ```

mod command;
/// Failures reported when handing work to a bridge worker or opening a socket.
pub mod error;
mod handle;
mod listener;
mod stream;
mod udp;
mod worker;

pub use error::BridgeError;
pub use handle::DpdkBridge;
pub use listener::BridgeTcpListener;
pub use stream::BridgeTcpStream;
pub use udp::BridgeUdpSocket;
pub use worker::BridgeWorkers;
