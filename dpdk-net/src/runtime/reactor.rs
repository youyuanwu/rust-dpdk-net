//! Async reactor for DPDK + smoltcp networking.
//!
//! The reactor drives the network stack by continuously polling DPDK for packets
//! and processing them through smoltcp.

use crate::device::DpdkDevice;

use super::{
    TcpPortLease, TcpPortRegistry, TcpRssPolicy, TcpWorkerLease, UdpPortLease, UdpPortRegistry,
    UdpRssPolicy, UdpWorkerLease,
};

use smoltcp::iface::{Interface, PollIngressSingleResult, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::Device;
use smoltcp::time::Instant;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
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
    tcp_leases: HashMap<SocketHandle, Rc<TcpPortLease>>,
    pub(crate) udp_ports: UdpPortRegistry,
    pub(crate) udp_rss: Option<UdpRssPolicy>,
    udp_worker: Option<UdpWorkerLease>,
    pub(crate) udp_leases: HashMap<SocketHandle, Rc<UdpPortLease>>,
    pub(crate) socket_scope_closed: bool,
    stopped: bool,
    /// Dropped TCP sockets awaiting close, TIME_WAIT expiry, or reset dispatch.
    pub(crate) orphaned_closing: Vec<SocketHandle>,
}

impl<D: Device> ReactorInner<D> {
    /// Retained tuples own their ports even in Closed (pending RST) or TIME_WAIT.
    /// Closed accepted sockets keep stale listen metadata, so only Listen state
    /// may reserve a port without a connection tuple.
    pub(crate) fn tcp_ports(sockets: &SocketSet<'_>) -> impl Iterator<Item = u16> {
        sockets.iter().filter_map(|(_, socket)| {
            let smoltcp::socket::Socket::Tcp(socket) = socket else {
                return None;
            };
            match socket.local_endpoint() {
                Some(endpoint) => Some(endpoint.port),
                None if socket.state() == smoltcp::socket::tcp::State::Listen => {
                    Some(socket.listen_endpoint().port)
                }
                None => None,
            }
        })
    }

    pub(crate) fn tcp_port_in_use(&self, port: u16) -> bool {
        Self::tcp_ports(&self.sockets).any(|used| used == port)
    }

    pub(crate) fn add_tcp_socket(
        &mut self,
        socket: smoltcp::socket::tcp::Socket<'static>,
        lease: Rc<TcpPortLease>,
    ) -> SocketHandle {
        let handle = self.sockets.add(socket);
        self.tcp_leases.insert(handle, lease);
        handle
    }

    fn remove_tcp_socket(&mut self, handle: SocketHandle) {
        self.sockets.remove(handle);
        self.tcp_leases.remove(&handle);
    }

    fn close_tcp_socket(socket: &mut smoltcp::socket::tcp::Socket<'_>, abort: bool) {
        use smoltcp::socket::tcp::State;

        if abort
            || !matches!(
                socket.state(),
                State::Closed
                    | State::TimeWait
                    | State::FinWait1
                    | State::FinWait2
                    | State::Closing
                    | State::LastAck
            )
        {
            socket.abort();
        }
    }

    /// Keep graceful close and TIME_WAIT running after the stream is dropped.
    /// Other live streams are aborted, then retained until smoltcp releases their tuple.
    pub(crate) fn retire_tcp_socket(&mut self, handle: SocketHandle) {
        use smoltcp::socket::tcp::{Socket, State};

        if self.orphaned_closing.contains(&handle) {
            return;
        }
        if self.stopped {
            self.remove_tcp_socket(handle);
            return;
        }
        let socket = self.sockets.get_mut::<Socket>(handle);
        if socket.state() == State::Closed && socket.local_endpoint().is_none() {
            self.remove_tcp_socket(handle);
            return;
        }
        Self::close_tcp_socket(socket, false);
        if socket.state() == State::Closed && socket.local_endpoint().is_none() {
            self.remove_tcp_socket(handle);
            return;
        }
        self.orphaned_closing.push(handle);
    }

    fn shutdown_sockets(&mut self, abort: bool) {
        self.socket_scope_closed = true;
        if abort {
            self.tcp_ports.close();
            self.udp_ports.close();
        }
        self.udp_leases.clear();
        for (_, socket) in self.sockets.iter_mut() {
            match socket {
                smoltcp::socket::Socket::Tcp(socket) => Self::close_tcp_socket(socket, abort),
                smoltcp::socket::Socket::Udp(socket) => socket.close(),
            }
        }
        if abort {
            for handle in std::mem::take(&mut self.orphaned_closing) {
                self.remove_tcp_socket(handle);
            }
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.shutdown_sockets(true);
    }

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

    /// Reclaim only sockets whose close or reset has released the connection tuple.
    fn cleanup_orphaned(&mut self) {
        use smoltcp::socket::tcp::State;

        let mut retired = Vec::new();
        self.orphaned_closing.retain(|&handle| {
            let socket = self.sockets.get::<smoltcp::socket::tcp::Socket>(handle);
            // Closed can still have an RST pending; TIME_WAIT still owns its tuple.
            if socket.state() == State::Closed && socket.local_endpoint().is_none() {
                retired.push(handle);
                false
            } else {
                true
            }
        });
        for handle in retired {
            self.remove_tcp_socket(handle);
        }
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
                tcp_leases: HashMap::new(),
                udp_ports: UdpPortRegistry::standalone(),
                udp_rss: None,
                udp_worker: None,
                udp_leases: HashMap::new(),
                socket_scope_closed: false,
                stopped: false,
                orphaned_closing: Vec::new(),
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
    /// before sleeping. A false result still requires checking `poll_delay`.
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

/// Handle to the reactor for creating sockets
#[derive(Clone)]
pub struct ReactorHandle {
    pub(crate) inner: Rc<RefCell<ReactorInner<DpdkDevice>>>,
}

impl ReactorHandle {
    /// End this reactor's socket scope. New socket operations are rejected.
    ///
    /// Open TCP sockets are reset; already-closing TCP sockets retain their
    /// FIN/TIME_WAIT lifecycle. Keep polling until [`Self::cleanup_pending`]
    /// becomes false. UDP sockets are closed and their queued datagrams discarded.
    /// Handle-owned entries remain until their socket handles are dropped.
    pub fn shutdown_sockets(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.shutdown_sockets(false);
    }

    /// Reclaim abandoned socket/packet state after a fatal worker failure.
    ///
    /// Closes the shared TCP group permanently; no wire-close is guaranteed.
    /// Handle-owned entries remain until their socket handles are dropped.
    pub fn abort_sockets(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.stop();
        inner.device.discard_pending_packets();
    }

    pub fn is_shutdown(&self) -> bool {
        self.inner.borrow().socket_scope_closed
    }

    /// Number of handle-owned and abandoned sockets still retained.
    pub fn socket_count(&self) -> usize {
        self.inner.borrow().sockets.iter().count()
    }

    /// Whether abandoned sockets or buffered TX still need reactor polling.
    ///
    /// Handle-owned entries are not pending cleanup until their handles are dropped.
    pub fn cleanup_pending(&self) -> bool {
        let inner = self.inner.borrow();
        !inner.orphaned_closing.is_empty() || inner.device.has_pending_tx()
    }

    /// Whether dropped TCP sockets still need reset/close/TIME_WAIT polling.
    pub fn tcp_cleanup_pending(&self) -> bool {
        !self.inner.borrow().orphaned_closing.is_empty()
    }

    pub fn tcp_group_closed(&self) -> bool {
        self.inner.borrow().tcp_ports.is_closed()
    }

    pub fn udp_group_closed(&self) -> bool {
        self.inner.borrow().udp_ports.is_closed()
    }
    /// Get the first IP address assigned to this reactor's network interface.
    ///
    /// Returns `None` if no IP addresses are configured on the interface.
    pub fn ip_addr(&self) -> Option<smoltcp::wire::IpAddress> {
        let inner = self.inner.borrow();
        inner.iface.ip_addrs().first().map(|cidr| cidr.address())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::iface::Config;
    use smoltcp::phy::{DeviceCapabilities, Loopback, Medium, RxToken};
    use smoltcp::socket::tcp::{self, State};
    use smoltcp::wire::{
        EthernetAddress, EthernetFrame, IpAddress, IpCidr, Ipv4Address, Ipv4Packet, TcpPacket,
    };

    const LOCAL_PORT: u16 = 49152;
    const SERVER_PORT: u16 = 8080;

    struct TestDevice {
        inner: Loopback,
        blocked: bool,
    }

    impl Device for TestDevice {
        type RxToken<'a> = <Loopback as Device>::RxToken<'a>;
        type TxToken<'a> = <Loopback as Device>::TxToken<'a>;

        fn receive(
            &mut self,
            timestamp: Instant,
        ) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
            if self.blocked {
                None
            } else {
                self.inner.receive(timestamp)
            }
        }

        fn transmit(&mut self, timestamp: Instant) -> Option<Self::TxToken<'_>> {
            if self.blocked {
                None
            } else {
                self.inner.transmit(timestamp)
            }
        }

        fn capabilities(&self) -> DeviceCapabilities {
            self.inner.capabilities()
        }
    }

    struct TestNetwork {
        inner: ReactorInner<TestDevice>,
        client: SocketHandle,
        server: SocketHandle,
        millis: i64,
    }

    impl TestNetwork {
        fn new() -> Self {
            let mut device = TestDevice {
                inner: Loopback::new(Medium::Ethernet),
                blocked: false,
            };
            let mut iface = Interface::new(
                Config::new(EthernetAddress([2, 0, 0, 0, 0, 1]).into()),
                &mut device,
                Instant::from_millis(0),
            );
            let ip = IpAddress::Ipv4(Ipv4Address::new(192, 0, 2, 1));
            iface.update_ip_addrs(|addresses| {
                addresses.push(IpCidr::new(ip, 24)).unwrap();
            });
            let socket = || {
                let mut socket = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0; 64]),
                    tcp::SocketBuffer::new(vec![0; 64]),
                );
                socket.set_ack_delay(None);
                socket
            };
            let mut server = socket();
            server.listen(SERVER_PORT).unwrap();
            let mut client = socket();
            client
                .connect(iface.context(), (ip, SERVER_PORT), LOCAL_PORT)
                .unwrap();
            let mut sockets = SocketSet::new(vec![]);
            let client = sockets.add(client);
            let server = sockets.add(server);
            let ports = TcpPortRegistry::new(0, Ipv4Address::new(192, 0, 2, 1), 2).unwrap();
            let leases = HashMap::from([
                (client, ports.connect(0, LOCAL_PORT, [], |_| true).unwrap()),
                (server, ports.listen(1, SERVER_PORT).unwrap()),
            ]);
            let mut network = Self {
                inner: ReactorInner {
                    device,
                    iface,
                    sockets,
                    tcp_ports: ports,
                    tcp_queue: 0,
                    tcp_rss: None,
                    tcp_worker: None,
                    tcp_leases: leases,
                    udp_ports: UdpPortRegistry::standalone(),
                    udp_rss: None,
                    udp_worker: None,
                    udp_leases: HashMap::new(),
                    socket_scope_closed: false,
                    stopped: false,
                    orphaned_closing: vec![],
                },
                client,
                server,
                millis: 0,
            };
            for _ in 0..100 {
                network.tick(1);
                if network.state(client) == State::Established
                    && network.state(server) == State::Established
                {
                    return network;
                }
            }
            panic!("TCP fixture handshake did not finish");
        }

        fn state(&self, handle: SocketHandle) -> State {
            self.inner.sockets.get::<tcp::Socket>(handle).state()
        }

        fn tick(&mut self, millis: i64) {
            self.millis += millis;
            let now = Instant::from_millis(self.millis);
            for _ in 0..DEFAULT_INGRESS_BATCH_SIZE {
                if matches!(
                    self.inner.poll_ingress_single(now),
                    PollIngressSingleResult::None
                ) {
                    break;
                }
            }
            self.inner.poll_egress(now);
            self.inner.cleanup_orphaned();
        }
    }

    #[test]
    fn shutdown_retains_owned_entries_and_drains_abandoned_resets() {
        let mut network = TestNetwork::new();
        let mut udp = smoltcp::socket::udp::Socket::new(
            smoltcp::socket::udp::PacketBuffer::new(
                vec![smoltcp::socket::udp::PacketMetadata::EMPTY; 1],
                vec![0; 64],
            ),
            smoltcp::socket::udp::PacketBuffer::new(
                vec![smoltcp::socket::udp::PacketMetadata::EMPTY; 1],
                vec![0; 64],
            ),
        );
        udp.bind(57000).unwrap();
        let udp = network.inner.sockets.add(udp);
        network.inner.device.blocked = true;
        network.inner.retire_tcp_socket(network.client);
        network.inner.shutdown_sockets(false);
        assert!(network.inner.socket_scope_closed);
        assert_eq!(network.inner.sockets.iter().count(), 3);
        assert_eq!(network.inner.orphaned_closing, [network.client]);
        assert!(
            !network
                .inner
                .sockets
                .get::<smoltcp::socket::udp::Socket>(udp)
                .is_open()
        );
        for _ in 0..3 {
            network.tick(1);
            assert_eq!(network.inner.tcp_ports.reserved_ports(), 2);
        }
        network.inner.device.blocked = false;
        network.tick(1);
        assert_eq!(network.inner.sockets.iter().count(), 2);
        assert!(network.inner.orphaned_closing.is_empty());
        assert_eq!(network.inner.tcp_ports.reserved_ports(), 1);
        network.inner.retire_tcp_socket(network.server);
        network.inner.sockets.remove(udp);
        assert!(network.inner.sockets.iter().next().is_none());
        assert_eq!(network.inner.tcp_ports.reserved_ports(), 0);
    }

    #[test]
    fn shutdown_retains_time_wait_and_stopping_quarantines_the_group() {
        let mut network = TestNetwork::new();
        network
            .inner
            .sockets
            .get_mut::<tcp::Socket>(network.client)
            .close();
        for _ in 0..100 {
            network.tick(1);
            if network.state(network.server) == State::CloseWait {
                break;
            }
        }
        network
            .inner
            .sockets
            .get_mut::<tcp::Socket>(network.server)
            .close();
        for _ in 0..100 {
            network.tick(1);
            if network.state(network.client) == State::TimeWait {
                break;
            }
        }
        assert_eq!(network.state(network.client), State::TimeWait);
        network.inner.retire_tcp_socket(network.client);
        network.inner.retire_tcp_socket(network.server);
        network.inner.shutdown_sockets(false);
        network.tick(9_999);
        assert_eq!(network.state(network.client), State::TimeWait);
        network.tick(1);
        assert!(network.inner.sockets.iter().next().is_none());
        assert_eq!(network.inner.tcp_ports.reserved_ports(), 0);

        let mut failed = TestNetwork::new();
        failed.inner.retire_tcp_socket(failed.client);
        let server = failed.server;
        let inner = Rc::new(RefCell::new(failed.inner));
        let reactor = Reactor {
            inner: inner.clone(),
        };
        drop(reactor);
        assert!(inner.borrow().socket_scope_closed);
        assert!(inner.borrow().stopped);
        assert!(inner.borrow().tcp_ports.is_closed());
        assert_eq!(inner.borrow().sockets.iter().count(), 1);
        assert_eq!(inner.borrow().tcp_ports.reserved_ports(), 1);
        inner.borrow_mut().retire_tcp_socket(server);
        assert!(inner.borrow().sockets.iter().next().is_none());
        assert_eq!(inner.borrow().tcp_ports.reserved_ports(), 0);
    }

    #[test]
    fn closed_accepted_sockets_do_not_reserve_listener_ports() {
        for reset in [true, false] {
            let mut network = TestNetwork::new();
            assert!(network.inner.tcp_port_in_use(SERVER_PORT));
            let client = network.inner.sockets.get_mut::<tcp::Socket>(network.client);
            if reset {
                client.abort();
            } else {
                client.close();
                for _ in 0..100 {
                    network.tick(1);
                    if network.state(network.server) == State::CloseWait {
                        break;
                    }
                }
                assert_eq!(network.state(network.server), State::CloseWait);
                network
                    .inner
                    .sockets
                    .get_mut::<tcp::Socket>(network.server)
                    .close();
            }
            for _ in 0..100 {
                network.tick(1);
                if network.state(network.server) == State::Closed {
                    break;
                }
            }
            let server = network.inner.sockets.get::<tcp::Socket>(network.server);
            assert_eq!(server.state(), State::Closed);
            assert!(server.local_endpoint().is_none());
            assert_eq!(network.inner.sockets.iter().count(), 2);
            assert!(!network.inner.tcp_port_in_use(SERVER_PORT));
        }
    }

    #[test]
    fn dropped_sockets_reserve_ports_until_time_wait_expires() {
        for drop_before_time_wait in [false, true] {
            let mut network = TestNetwork::new();
            network
                .inner
                .sockets
                .get_mut::<tcp::Socket>(network.client)
                .close();
            if drop_before_time_wait {
                network.inner.retire_tcp_socket(network.client);
            }
            for _ in 0..100 {
                network.tick(1);
                if network.state(network.client) == State::FinWait2 {
                    break;
                }
            }
            assert_eq!(network.state(network.client), State::FinWait2);
            assert_eq!(network.state(network.server), State::CloseWait);
            network
                .inner
                .sockets
                .get_mut::<tcp::Socket>(network.server)
                .close();
            for _ in 0..100 {
                network.tick(1);
                assert!(network.inner.tcp_port_in_use(LOCAL_PORT));
                if network.state(network.client) == State::TimeWait {
                    break;
                }
            }
            assert_eq!(network.state(network.client), State::TimeWait);
            if !drop_before_time_wait {
                network.inner.retire_tcp_socket(network.client);
            }
            assert!(network.inner.tcp_port_in_use(LOCAL_PORT));
            network.tick(9_999);
            assert!(network.inner.tcp_port_in_use(LOCAL_PORT));
            assert!(matches!(
                network.inner.tcp_ports.connect(1, LOCAL_PORT, [], |_| true),
                Err(crate::socket::ConnectError::AddrInUse)
            ));
            assert_eq!(network.state(network.client), State::TimeWait);
            network.tick(1);
            assert!(!network.inner.tcp_port_in_use(LOCAL_PORT));
            drop(
                network
                    .inner
                    .tcp_ports
                    .connect(1, LOCAL_PORT, [], |_| true)
                    .unwrap(),
            );
            assert!(network.inner.orphaned_closing.is_empty());
            assert_eq!(network.inner.sockets.iter().count(), 1);
        }
    }

    #[test]
    fn dropped_sockets_keep_pending_resets_across_tx_backpressure() {
        for explicitly_aborted in [false, true] {
            let mut network = TestNetwork::new();
            if explicitly_aborted {
                network
                    .inner
                    .sockets
                    .get_mut::<tcp::Socket>(network.client)
                    .abort();
            }
            network.inner.device.blocked = true;
            network.inner.retire_tcp_socket(network.client);
            for _ in 0..3 {
                network.tick(1);
                assert!(network.inner.tcp_port_in_use(LOCAL_PORT));
                assert_eq!(network.state(network.client), State::Closed);
                assert_eq!(network.inner.orphaned_closing, [network.client]);
                assert!(matches!(
                    network.inner.tcp_ports.connect(1, LOCAL_PORT, [], |_| true),
                    Err(crate::socket::ConnectError::AddrInUse)
                ));
            }
            network.inner.device.blocked = false;
            network.tick(1);
            assert!(!network.inner.tcp_port_in_use(LOCAL_PORT));
            assert!(network.inner.orphaned_closing.is_empty());
            assert_eq!(network.inner.sockets.iter().count(), 1);
            let (reset, _) = network
                .inner
                .device
                .inner
                .receive(Instant::from_millis(network.millis))
                .expect("Reset was not handed to the device");
            reset.consume(|bytes| {
                let ethernet = EthernetFrame::new_checked(bytes).unwrap();
                let ipv4 = Ipv4Packet::new_checked(ethernet.payload()).unwrap();
                let tcp = TcpPacket::new_checked(ipv4.payload()).unwrap();
                assert!(tcp.rst());
                assert_eq!(tcp.src_port(), LOCAL_PORT);
                assert_eq!(tcp.dst_port(), SERVER_PORT);
            });
        }
    }
}
