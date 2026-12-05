//! Async reactor for DPDK + smoltcp networking.
//!
//! The reactor drives the network stack by continuously polling DPDK for packets
//! and processing them through smoltcp.

use crate::device::DpdkDevice;

use super::port_allocator::TcpPortAllocator;

use smoltcp::iface::{Interface, PollIngressSingleResult, SocketHandle, SocketSet};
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
    /// Search cursor only; port ownership comes from this reactor's socket set.
    tcp_port_allocator: TcpPortAllocator,
    /// Dropped TCP sockets awaiting close, TIME_WAIT expiry, or reset dispatch.
    pub(crate) orphaned_closing: Vec<SocketHandle>,
}

impl<D: Device> ReactorInner<D> {
    /// Retained tuples own their ports even in Closed (pending RST) or TIME_WAIT.
    /// Closed accepted sockets keep stale listen metadata, so only Listen state
    /// may reserve a port without a connection tuple.
    fn tcp_ports(sockets: &SocketSet<'_>) -> impl Iterator<Item = u16> {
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

    pub(crate) fn allocate_tcp_port(&mut self) -> Option<u16> {
        self.tcp_port_allocator
            .allocate(Self::tcp_ports(&self.sockets))
    }

    /// Keep graceful close and TIME_WAIT running after the stream is dropped.
    /// Other live streams are aborted, then retained until smoltcp releases their tuple.
    pub(crate) fn retire_tcp_socket(&mut self, handle: SocketHandle) {
        use smoltcp::socket::tcp::{Socket, State};

        let socket = self.sockets.get_mut::<Socket>(handle);
        if socket.state() == State::Closed && socket.local_endpoint().is_none() {
            self.sockets.remove(handle);
            return;
        }
        if !matches!(
            socket.state(),
            State::Closed
                | State::TimeWait
                | State::FinWait1
                | State::FinWait2
                | State::Closing
                | State::LastAck
        ) {
            socket.abort();
        }
        self.orphaned_closing.push(handle);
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
    fn poll_egress(&mut self, timestamp: Instant) {
        let ReactorInner {
            device,
            iface,
            sockets,
            ..
        } = self;
        iface.poll_egress(timestamp, device, sockets);
    }

    /// Reclaim only sockets whose close or reset has released the connection tuple.
    fn cleanup_orphaned(&mut self) {
        use smoltcp::socket::tcp::State;

        self.orphaned_closing.retain(|&handle| {
            let socket = self.sockets.get::<smoltcp::socket::tcp::Socket>(handle);
            // Closed can still have an RST pending; TIME_WAIT still owns its tuple.
            if socket.state() == State::Closed && socket.local_endpoint().is_none() {
                self.sockets.remove(handle);
                false
            } else {
                true
            }
        });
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
        Self {
            inner: Rc::new(RefCell::new(ReactorInner {
                device,
                iface,
                sockets: SocketSet::new(vec![]),
                tcp_port_allocator: TcpPortAllocator::new(),
                orphaned_closing: Vec::new(),
            })),
        }
    }

    /// Get a handle to the reactor's inner state (for creating sockets)
    pub fn handle(&self) -> ReactorHandle {
        ReactorHandle {
            inner: self.inner.clone(),
        }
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
            let timestamp = Instant::from(std::time::Instant::now());
            let mut packets_processed = 0;

            // Process ingress in batches
            loop {
                let result = {
                    let mut inner = self.inner.borrow_mut();
                    inner.poll_ingress_single(timestamp)
                };

                match result {
                    PollIngressSingleResult::None => break,
                    _ => {
                        packets_processed += 1;
                        if packets_processed >= batch_size {
                            // Hit batch limit - break to run egress before yielding
                            // This prevents DoS: we must send ACKs/responses, not just receive
                            break;
                        }
                    }
                }
            }

            // Process egress (bounded work - just transmits queued packets)
            {
                let mut inner = self.inner.borrow_mut();
                inner.poll_egress(timestamp);
            }

            // Egress may release reset tuples or expire TIME_WAIT; blocked sends remain owned.
            {
                let mut inner = self.inner.borrow_mut();
                inner.cleanup_orphaned();
            }

            // Yield to let other async tasks run (accept handlers, recv futures, etc.)
            // Without this, spawned tasks would starve during idle periods
            yield_now().await;
        }
    }
}

/// Handle to the reactor for creating sockets
#[derive(Clone)]
pub struct ReactorHandle {
    pub(crate) inner: Rc<RefCell<ReactorInner<DpdkDevice>>>,
}

impl ReactorHandle {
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
            let mut network = Self {
                inner: ReactorInner {
                    device,
                    iface,
                    sockets,
                    tcp_port_allocator: TcpPortAllocator::new(),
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
            assert_eq!(network.state(network.client), State::TimeWait);
            network.tick(1);
            assert!(!network.inner.tcp_port_in_use(LOCAL_PORT));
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
