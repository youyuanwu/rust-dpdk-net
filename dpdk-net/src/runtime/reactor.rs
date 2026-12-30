//! Async reactor for DPDK + smoltcp networking.
//!
//! Each reactor turn polls DPDK for packets and processes them through smoltcp.

use crate::device::DpdkDevice;

use super::ports::PortRegistry;
use super::rss::RssPolicy;
use super::sockets::SocketOwnership;
use super::{
    ReactorHandle, TcpPortRegistry, TcpRssPolicy, TcpWorkerLease, UdpPortRegistry, UdpRssPolicy,
    UdpWorkerLease,
};

use smoltcp::iface::{Interface, PollIngressSingleResult, PollResult, SocketSet};
use smoltcp::phy::Device;
use smoltcp::time::Instant;
use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::rc::Rc;
use std::task::{Context, Poll};

/// Yield control back to the async runtime scheduler.
///
/// Returns `Pending` once (re-registering the waker) then `Ready(())`,
/// giving other tasks a chance to run. This is runtime-agnostic and
/// works with any async executor (tokio, async-std, smol, etc.).
async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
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
    /// Packet device polled by this reactor.
    pub device: D,
    /// Network interface and routing state owned by the worker.
    pub iface: Interface,
    /// Sockets serviced by this interface.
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
    fn poll_smoltcp(&mut self, now: Instant, batch_size: usize) -> bool {
        let mut received = false;
        for _ in 0..batch_size.max(1) {
            if matches!(
                self.iface
                    .poll_ingress_single(now, &mut self.device, &mut self.sockets),
                PollIngressSingleResult::None
            ) {
                break;
            }
            received = true;
        }
        // Never let a full ingress batch starve ACKs or queued sends.
        let sent = self
            .iface
            .poll_egress(now, &mut self.device, &mut self.sockets);
        received || matches!(sent, PollResult::SocketStateChanged)
    }
}

impl ReactorInner<DpdkDevice> {
    fn poll_turn(&mut self, now: Instant, batch_size: usize) -> bool {
        let progress = self.poll_smoltcp(now, batch_size);
        self.device.flush_tx();
        self.cleanup_orphaned();
        // Consume the fragment progress flag even when smoltcp made progress.
        self.device.needs_poll() || progress
    }

    fn validate_rss<const FLOW: u64, const PROTOCOL: u8>(
        &self,
        policy: &RssPolicy<FLOW>,
        ports: &PortRegistry<PROTOCOL>,
        configured: bool,
    ) -> crate::api::Result<()> {
        if configured
            || self.sockets.iter().next().is_some()
            || ports.domain() != Some(policy.domain())
            || self.iface.ip_addrs().len() != 1
        {
            return Err(crate::api::Errno::EINVAL);
        }
        policy.check_unchanged().map_err(|error| match error {
            crate::socket::ConnectError::Device(cause) => cause,
            _ => crate::api::Errno::EOPNOTSUPP,
        })
    }
}

/// The async reactor that drives DPDK + smoltcp
///
/// This must be polled repeatedly to make progress on network I/O.
/// Drive it and its socket futures on the same thread.
pub struct Reactor<D: Device> {
    inner: Rc<RefCell<ReactorInner<D>>>,
}

impl Reactor<DpdkDevice> {
    /// Create a new reactor with the given DPDK device and interface.
    ///
    /// Initialize the interface with the same monotonic clock as reactor polling:
    /// `std::time::Instant::now()` for standalone polling or [`super::Runtime::now`]
    /// when using [`super::NetworkPoller`].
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
        inner.validate_rss(&policy, &inner.tcp_ports, inner.tcp_rss.is_some())?;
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
        inner.validate_rss(&policy, &inner.udp_ports, inner.udp_rss.is_some())?;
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

    /// Drive a bounded turn. True means progress or buffered work: poll again
    /// before sleeping. After arming RX, repeat the turn and check both
    /// [`Self::poll_software_ready`] and [`Self::poll_delay`] before parking.
    pub fn poll_turn(&mut self, now: Instant) -> bool {
        self.inner
            .borrow_mut()
            .poll_turn(now, DEFAULT_INGRESS_BATCH_SIZE)
    }

    pub(super) fn is_shutdown(&self) -> bool {
        self.inner.borrow().socket_scope_closed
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

    /// Busy-poll the reactor until `cancel` is set or the socket group closes.
    ///
    /// Drive this future alongside the socket tasks on the same thread.
    /// For a Tokio `LocalSet` example, see the [runtime module](crate::runtime).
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
    /// ```no_run
    /// # use dpdk_net::device::DpdkDevice;
    /// # use dpdk_net::runtime::Reactor;
    /// # use smoltcp::iface::Interface;
    /// # use std::cell::Cell;
    /// # use std::rc::Rc;
    /// # async fn example(device: DpdkDevice, iface: Interface, cancel: Rc<Cell<bool>>) {
    /// let reactor = Reactor::new(device, iface);
    /// // Another local task sets the shared cancellation flag.
    /// reactor.run(cancel).await;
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
        let handle = self.handle();
        while !cancel.get() && !handle.group_closed() {
            let now = Instant::from(std::time::Instant::now());
            self.inner.borrow_mut().poll_turn(now, batch_size);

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
