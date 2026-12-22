use super::*;
use smoltcp::iface::{Config, SocketHandle};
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

    fn receive(&mut self, timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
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
        let ports = TcpPortRegistry::new(0, Ipv4Address::new(192, 0, 2, 1), 2).unwrap();
        let client_lease = ports.connect(0, LOCAL_PORT, [], |_| true).unwrap();
        let server_lease = ports.listen(1, SERVER_PORT).unwrap();
        let mut inner = ReactorInner {
            device,
            iface,
            sockets: SocketSet::new(vec![]),
            tcp_ports: ports,
            tcp_queue: 0,
            tcp_rss: None,
            tcp_worker: None,
            udp_ports: UdpPortRegistry::standalone(),
            udp_rss: None,
            udp_worker: None,
            ownership: SocketOwnership::default(),
            socket_scope_closed: false,
        };
        let client = inner.add_tcp_socket(client, client_lease);
        let server = inner.add_tcp_socket(server, server_lease);
        let mut network = Self {
            inner,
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
    assert_eq!(network.inner.ownership.orphaned_closing, [network.client]);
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
    assert!(network.inner.ownership.orphaned_closing.is_empty());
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
    assert!(inner.borrow().ownership.stopped);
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
        assert!(network.inner.ownership.orphaned_closing.is_empty());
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
            assert_eq!(network.inner.ownership.orphaned_closing, [network.client]);
            assert!(matches!(
                network.inner.tcp_ports.connect(1, LOCAL_PORT, [], |_| true),
                Err(crate::socket::ConnectError::AddrInUse)
            ));
        }
        network.inner.device.blocked = false;
        network.tick(1);
        assert!(!network.inner.tcp_port_in_use(LOCAL_PORT));
        assert!(network.inner.ownership.orphaned_closing.is_empty());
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
