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
//! With Tokio, drive the reactor and its sockets on the same `LocalSet`.
//! This example accepts one connection and stops polling after it closes.
//!
//! ```no_run
//! use dpdk_net::device::DpdkDevice;
//! use dpdk_net::runtime::Reactor;
//! use dpdk_net::socket::TcpListener;
//! use smoltcp::iface::Interface;
//! use std::cell::Cell;
//! use std::rc::Rc;
//! use tokio::runtime::Builder;
//! use tokio::task::LocalSet;
//!
//! fn example(device: DpdkDevice, iface: Interface) {
//!     let rt = Builder::new_current_thread().build().unwrap();
//!
//!     LocalSet::new().block_on(&rt, async {
//!         let reactor = Reactor::new(device, iface);
//!         let handle = reactor.handle();
//!         let cancel = Rc::new(Cell::new(false));
//!         let mut listener = TcpListener::bind(&handle, 8080, 4096, 4096).unwrap();
//!         let progress = tokio::task::spawn_local(reactor.run(cancel.clone()));
//!
//!         let stream = listener.accept().await.unwrap();
//!         stream.close().await.unwrap();
//!         cancel.set(true);
//!         progress.await.unwrap();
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
