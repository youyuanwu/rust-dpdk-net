//! Async reactor for DPDK + smoltcp networking.
//!
//! The reactor drives the network stack by continuously polling DPDK for packets
//! and processing them through smoltcp.

use crate::device::DpdkDevice;

use super::sockets::SocketOwnership;
use super::{
    ReactorHandle, TcpPortRegistry, TcpRssPolicy, TcpWorkerLease, UdpPortRegistry, UdpRssPolicy,
    UdpWorkerLease,
};

use smoltcp::iface::{Interface, PollIngressSingleResult, PollResult, SocketSet};
use smoltcp::phy::Device;
use smoltcp::time::Instant;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

/// Yield control back to the async runtime scheduler.
///
/// Returns `Pending` once (re-registering the waker) then `Ready(())`,
/// giving other tasks a chance to run. This is runtime-agnostic and
/// works with any async executor (tokio, async-std, smol, etc.).
fn yield_now() -> impl Future<Output = ()> {
    struct YieldNow(bool);

    impl Future for YieldNow {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 {
                Poll::Ready(())
            } else {
                self.0 = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    YieldNow(false)
}

/// Default number of packets to process before yielding to other tasks.
/// This balances responsiveness with throughput.
const DEFAULT_INGRESS_BATCH_SIZE: usize = 32;

/// Shared state for the async reactor
///
/// This holds all the smoltcp state and provides interior mutability
/// so that futures can access it.
///
/// Wakers are managed by smoltcp's socket API directly via
/// `register_recv_waker()` and `register_send_waker()`.
pub struct ReactorInner<D: Device> {
    pub device: D,
    pub iface: Interface,
    pub sockets: SocketSet<'static>,
    pub(crate) tcp_ports: TcpPortRegistry,
    pub(crate) tcp_queue: u16,
    pub(crate) tcp_rss: Option<TcpRssPolicy>,
    tcp_worker: Option<TcpWorkerLease>,
    pub(crate) udp_ports: UdpPortRegistry,
    pub(crate) udp_rss: Option<UdpRssPolicy>,
    udp_worker: Option<UdpWorkerLease>,
    pub(super) ownership: SocketOwnership,
    pub(crate) socket_scope_closed: bool,
}

impl<D: Device> ReactorInner<D> {
    /// Process one incoming packet (bounded work).
    ///
    /// Returns whether a packet was processed and whether socket state changed.
    fn poll_ingress_single(&mut self, timestamp: Instant) -> PollIngressSingleResult {
        let ReactorInner {
            device,
            iface,
            sockets,
            ..
        } = self;
        iface.poll_ingress_single(timestamp, device, sockets)
    }

    /// Transmit queued packets (bounded work).
    fn poll_egress(&mut self, timestamp: Instant) -> PollResult {
        let ReactorInner {
            device,
            iface,
            sockets,
            ..
        } = self;
        iface.poll_egress(timestamp, device, sockets)
    }
}

/// The async reactor that drives DPDK + smoltcp
///
/// This must be polled repeatedly to make progress on network I/O.
/// Use with tokio's single-threaded runtime (`current_thread`).
pub struct Reactor<D: Device> {
    inner: Rc<RefCell<ReactorInner<D>>>,
}

impl Reactor<DpdkDevice> {
    /// Create a new reactor with the given DPDK device and interface.
    ///
    /// Initialize the interface with
    /// `smoltcp::time::Instant::from(std::time::Instant::now())` so its timers
    /// use the same monotonic clock as reactor polling.
    pub fn new(device: DpdkDevice, iface: Interface) -> Self {
        Self::create(device, iface, TcpPortRegistry::standalone(), None)
    }

    fn create(
        device: DpdkDevice,
        iface: Interface,
        tcp_ports: TcpPortRegistry,
        tcp_worker: Option<TcpWorkerLease>,
    ) -> Self {
        let (_, tcp_queue) = device.tcp_queue();
        Self {
            inner: Rc::new(RefCell::new(ReactorInner {
                device,
                iface,
                sockets: SocketSet::new(vec![]),
                tcp_ports,
                tcp_queue,
                tcp_rss: None,
                tcp_worker,
                udp_ports: UdpPortRegistry::standalone(),
                udp_rss: None,
                udp_worker: None,
                ownership: SocketOwnership::default(),
                socket_scope_closed: false,
            })),
        }
    }

    /// Construct a reactor sharing TCP ownership with the other queues.
    /// Each queue may attach once; a dropped owner permanently closes the group.
    pub fn new_with_tcp_ports(
        device: DpdkDevice,
        iface: Interface,
        ports: TcpPortRegistry,
    ) -> crate::api::Result<Self> {
        let (port, queue) = device.tcp_queue();
        let (_, address, _) = ports.domain().ok_or(crate::api::Errno::EINVAL)?;
        if !iface
            .ip_addrs()
            .iter()
            .any(|cidr| cidr.address() == address.into())
        {
            return Err(crate::api::Errno::EINVAL);
        }
        let worker = ports.attach(port, queue)?;
        Ok(Self::create(device, iface, ports, Some(worker)))
    }

    /// Configure verified reverse-flow RSS once, before creating TCP sockets.
    pub fn with_tcp_rss(self, policy: TcpRssPolicy) -> crate::api::Result<Self> {
        let mut inner = self.inner.borrow_mut();
        if inner.tcp_rss.is_some()
            || inner.sockets.iter().next().is_some()
            || inner.tcp_ports.domain() != Some(policy.domain())
            || inner.iface.ip_addrs().len() != 1
        {
            return Err(crate::api::Errno::EINVAL);
        }
        policy.check_unchanged().map_err(|error| match error {
            crate::socket::ConnectError::Device(cause) => cause,
            _ => crate::api::Errno::EOPNOTSUPP,
        })?;
        inner.tcp_rss = Some(policy);
        drop(inner);
        Ok(self)
    }

    /// Share UDP service/client port reservations before creating any sockets.
    pub fn with_udp_ports(self, ports: UdpPortRegistry) -> crate::api::Result<Self> {
        let mut inner = self.inner.borrow_mut();
        let (port, queue) = inner.device.tcp_queue();
        let (_, address, _) = ports.domain().ok_or(crate::api::Errno::EINVAL)?;
        if inner.udp_ports.domain().is_some()
            || inner.sockets.iter().next().is_some()
            || !inner
                .iface
                .ip_addrs()
                .iter()
                .any(|cidr| cidr.address() == address.into())
        {
            return Err(crate::api::Errno::EINVAL);
        }
        let worker = ports.attach(port, queue)?;
        inner.udp_ports = ports;
        inner.udp_worker = Some(worker);
        drop(inner);
        Ok(self)
    }

    /// Configure verified IPv4 UDP reply placement independently of TCP RSS.
    pub fn with_udp_rss(self, policy: UdpRssPolicy) -> crate::api::Result<Self> {
        let mut inner = self.inner.borrow_mut();
        if inner.udp_rss.is_some()
            || inner.sockets.iter().next().is_some()
            || inner.udp_ports.domain() != Some(policy.domain())
            || inner.iface.ip_addrs().len() != 1
        {
            return Err(crate::api::Errno::EINVAL);
        }
        policy.check_unchanged().map_err(|error| match error {
            crate::socket::ConnectError::Device(cause) => cause,
            _ => crate::api::Errno::EOPNOTSUPP,
        })?;
        inner.udp_rss = Some(policy);
        drop(inner);
        Ok(self)
    }

    /// Get a handle to the reactor's inner state (for creating sockets)
    pub fn handle(&self) -> ReactorHandle {
        ReactorHandle {
            inner: self.inner.clone(),
        }
    }

    /// Check peer inboxes and group closure before parking, without consuming
    /// frames. Poll again before each sleep, using the current task's context.
    pub fn poll_software_ready(&self, cx: &mut Context<'_>) -> Poll<()> {
        let inner = self.inner.borrow();
        if inner
            .tcp_worker
            .as_ref()
            .is_some_and(|worker| worker.poll_closed(cx).is_ready())
            || inner
                .udp_worker
                .as_ref()
                .is_some_and(|worker| worker.poll_closed(cx).is_ready())
        {
            return Poll::Ready(());
        }
        inner.device.poll_inboxes(cx)
    }

    fn turn(&self, now: Instant, batch_size: usize) -> bool {
        let mut inner = self.inner.borrow_mut();
        let mut received = false;
        for _ in 0..batch_size.max(1) {
            if matches!(
                inner.poll_ingress_single(now),
                PollIngressSingleResult::None
            ) {
                break;
            }
            received = true;
        }
        // Never let a full ingress batch starve ACKs or queued sends.
        let sent = matches!(inner.poll_egress(now), PollResult::SocketStateChanged);
        inner.device.flush_tx();
        inner.cleanup_orphaned();
        received || sent
    }

    /// Drive a bounded turn. True means progress or buffered work: poll again
    /// before sleeping. After arming RX, repeat the turn and check both
    /// [`Self::poll_software_ready`] and [`Self::poll_delay`] before parking.
    pub fn poll_turn(&mut self, now: Instant) -> bool {
        let progress = self.turn(now, DEFAULT_INGRESS_BATCH_SIZE);
        self.inner.borrow_mut().device.needs_poll() || progress
    }

    /// Time until the earliest protocol or device deadline. Use the same
    /// monotonic clock as `poll_turn`. None means there is no timer pending.
    pub fn poll_delay(&mut self, now: Instant) -> Option<std::time::Duration> {
        let mut inner = self.inner.borrow_mut();
        let ReactorInner {
            iface,
            sockets,
            device,
            ..
        } = &mut *inner;
        iface
            .poll_delay(now, sockets)
            .map(std::time::Duration::from)
            .into_iter()
            .chain(device.expiry_delay(now))
            .min()
    }

    /// Run the reactor forever, polling DPDK continuously with bounded work.
    ///
    /// Should be spawned as a background task (e.g. `tokio::task::spawn_local`).
    ///
    /// To avoid DoS from packet floods, this uses `poll_ingress_single()` to process
    /// packets in batches, yielding between batches. This ensures that even under
    /// heavy load, other async tasks get a chance to run.
    ///
    /// Uses the default batch size of 32 packets. For custom batch sizes, use
    /// [`run_with_batch_size`](Self::run_with_batch_size).
    ///
    /// # Example
    ///
    /// ```ignore
    /// # use dpdk_net::device::DpdkDevice;
    /// # use dpdk_net::runtime::Reactor;
    /// # use smoltcp::iface::Interface;
    /// # use std::cell::Cell;
    /// # use std::rc::Rc;
    /// # async fn example(device: DpdkDevice, iface: Interface) {
    /// let reactor = Reactor::new(device, iface);
    /// let handle = reactor.handle();
    /// let cancel = Rc::new(Cell::new(false));
    ///
    /// // Spawn reactor as background task
    /// tokio::task::spawn_local(async move {
    ///     reactor.run(cancel).await;
    /// });
    ///
    /// // Now use handle to create sockets...
    /// # }
    /// ```
    pub async fn run(self, cancel: Rc<Cell<bool>>) {
        self.run_with_batch_size(DEFAULT_INGRESS_BATCH_SIZE, cancel)
            .await
    }

    /// Run the reactor with a custom ingress batch size.
    ///
    /// `batch_size` controls how many packets are processed before yielding
    /// to other tasks. Higher values increase throughput but reduce responsiveness.
    /// Lower values improve latency for other tasks but add yield overhead.
    ///
    /// Recommended values:
    /// - 16-32: Good balance for mixed workloads
    /// - 64-128: High-throughput scenarios
    /// - 1-8: When latency for other tasks is critical
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use dpdk_net::device::DpdkDevice;
    /// # use dpdk_net::runtime::Reactor;
    /// # use smoltcp::iface::Interface;
    /// # use std::cell::Cell;
    /// # use std::rc::Rc;
    /// # async fn example(device: DpdkDevice, iface: Interface) {
    /// let reactor = Reactor::new(device, iface);
    /// let cancel = Rc::new(Cell::new(false));
    ///
    /// // Run with custom batch size
    /// reactor.run_with_batch_size(64, cancel).await;
    /// # }
    /// ```
    pub async fn run_with_batch_size(self, batch_size: usize, cancel: Rc<Cell<bool>>) {
        while !cancel.get() {
            if self.inner.borrow().tcp_ports.is_closed()
                || self.inner.borrow().udp_ports.is_closed()
            {
                break;
            }
            self.turn(Instant::from(std::time::Instant::now()), batch_size);

            // Yield to let other async tasks run (accept handlers, recv futures, etc.)
            // Without this, spawned tasks would starve during idle periods
            yield_now().await;
        }
    }
}

impl<D: Device> Drop for Reactor<D> {
    fn drop(&mut self) {
        self.inner.borrow_mut().stop();
    }
}

#[cfg(test)]
mod tests;
