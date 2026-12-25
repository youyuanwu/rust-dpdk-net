//! Async reactor support for DPDK + smoltcp networking.
//!
//! The reactor polls DPDK for packets and processes them through smoltcp.
//! Neither packet processing nor the idle policy requires a specific executor.
//!
//! # Architecture
//!
//! [`Reactor::run`] busy polls. For interrupt-assisted polling, use
//! [`NetworkPoller`] with a worker-local [`Runtime`] for readiness and timers.
//! [`PollMode::register_port`] prepares queue registrations before worker launch.
//!
//! ## How Wakers Work
//!
//! 1. **Reactor polls DPDK + smoltcp** in bounded turns
//! 2. **Socket futures register wakers** with smoltcp when they would block
//! 3. **smoltcp wakes those wakers** when socket state changes during poll
//! 4. **The executor schedules those tasks** to run
//!
//! # Example
//!
//! ```ignore
//! use dpdk_net::device::DpdkDevice;
//! use dpdk_net::runtime::Reactor;
//! use dpdk_net::socket::TcpListener;
//! use smoltcp::iface::Interface;
//! use std::cell::Cell;
//! use std::rc::Rc;
//! use tokio::runtime::Builder;
//!
//! fn example(device: DpdkDevice, iface: Interface) {
//!     let rt = Builder::new_current_thread().enable_all().build().unwrap();
//!
//!     rt.block_on(async {
//!         let reactor = Reactor::new(device, iface);
//!         let handle = reactor.handle();
//!         let cancel = Rc::new(Cell::new(false));
//!
//!         // Spawn the reactor polling task
//!         tokio::task::spawn_local(async move {
//!             reactor.run(cancel).await;
//!         });
//!
//!         // Use handle with socket types...
//!     });
//! }
//! ```

mod device;
mod notifier;
mod polling;
mod port_allocator;
mod ports;
mod reactor;
mod rss;
mod sockets;

pub use crate::api::rte::interrupt::RxSource;
pub use device::DeviceProfile;
pub use notifier::{FdNotifier, Runtime};
pub use polling::{NetworkPoller, PollMode, RxRegistration};
pub(crate) use ports::{TcpPortLease, TcpWorkerLease, UdpPortLease, UdpWorkerLease};
pub use ports::{TcpPortRegistry, UdpPortRegistry};
pub use reactor::{Reactor, ReactorInner};
pub use rss::{RssProfile, RssSnapshot, TcpRssPolicy, UdpRssPolicy};
pub use sockets::ReactorHandle;
