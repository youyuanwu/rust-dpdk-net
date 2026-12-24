//! ARP reply distribution through real DpdkDevice queues with controlled time.

use dpdk_net::api::rte::eth::EthDev;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::{ARP_INBOX_CAPACITY, ArpFanout, DpdkDevice};
use dpdk_net_test::eal::init_eal;
use dpdk_net_test::ring::{Packet, RingPort};
use dpdk_net_test::watchdog::Watchdog;
use smoltcp::iface::{Config, Interface, PollIngressSingleResult, SocketHandle, SocketSet};
use smoltcp::phy::{Device, RxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress,
    IpCidr, IpProtocol, Ipv4Address, Ipv4Packet, TcpPacket,
};
use std::sync::Arc;
use std::time::Duration;

const LOCAL_IP: Ipv4Address = Ipv4Address::new(10, 78, 0, 1);
const PEER_IP: Ipv4Address = Ipv4Address::new(10, 78, 0, 2);
const LOCAL_MAC: EthernetAddress = EthernetAddress([0x02, 0, 0, 0, 0, 1]);
const OLD_MAC: EthernetAddress = EthernetAddress([0x02, 0, 0, 0, 0, 2]);
const NEW_MAC: EthernetAddress = EthernetAddress([0x02, 0, 0, 0, 0, 3]);
const LOCAL_PORT: u16 = 50001;
const PEER_PORT: u16 = 8080;

struct Endpoint {
    device: DpdkDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
}

impl Endpoint {
    fn new(mut device: DpdkDevice, ip: Ipv4Address, mac: EthernetAddress) -> Self {
        let mut iface = Interface::new(
            Config::new(mac.into()),
            &mut device,
            Instant::from_millis(0),
        );
        iface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(IpAddress::Ipv4(ip), 24))
                .expect("Fixture has room for its single IPv4 address");
        });
        Self {
            device,
            iface,
            sockets: SocketSet::new(vec![]),
        }
    }

    fn poll(&mut self, millis: i64) {
        let now = Instant::from_millis(millis);
        self.iface.poll(now, &mut self.device, &mut self.sockets);
        // DpdkDevice flushes pending TX on the next RX poll.
        assert!(matches!(
            self.iface
                .poll_ingress_single(now, &mut self.device, &mut self.sockets),
            PollIngressSingleResult::None
        ));
    }

    fn connect(&mut self, millis: i64) -> dpdk_net::Result<SocketHandle> {
        self.iface.poll_maintenance(Instant::from_millis(millis));
        let mut socket = tcp_socket();
        socket.connect(
            self.iface.context(),
            (IpAddress::Ipv4(PEER_IP), PEER_PORT),
            LOCAL_PORT,
        )?;
        Ok(self.sockets.add(socket))
    }
}

fn tcp_socket() -> tcp::Socket<'static> {
    tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; 1024]),
        tcp::SocketBuffer::new(vec![0; 1024]),
    )
}

fn device(port: &RingPort, queue: u16, pool: &Arc<MemPool>) -> DpdkDevice {
    DpdkDevice::new(
        RxQueue::new(port.dev.port_id(), queue),
        TxQueue::new(port.dev.port_id(), queue),
        pool.clone(),
        1500,
        2048,
    )
}

struct ArpQueues {
    queues: [Endpoint; 2],
    port: RingPort,
}

impl ArpQueues {
    fn new(name: &str, pool: &Arc<MemPool>) -> dpdk_net::Result<Self> {
        Self::with_producer(name, pool, 0)
    }

    fn with_producer(name: &str, pool: &Arc<MemPool>, producer: u16) -> dpdk_net::Result<Self> {
        let mut port = RingPort::new(name, 2, 64, pool, Some(pool))?;
        port.start(pool)?;
        let mut endpoints = ArpFanout::with_producer(&[0, 1], producer)?.into_iter();
        let mut endpoint = |queue| -> dpdk_net::Result<Endpoint> {
            let device = device(&port, queue, pool)
                .with_arp_fanout(endpoints.next().ok_or("Missing ARP endpoint")?)?;
            Ok(Endpoint::new(device, LOCAL_IP, LOCAL_MAC))
        };
        let queues = [endpoint(0)?, endpoint(1)?];
        Ok(Self { queues, port })
    }

    fn learn(
        &mut self,
        pool: &Arc<MemPool>,
        mac: EthernetAddress,
        millis: i64,
    ) -> dpdk_net::Result<()> {
        self.deliver_reply(pool, &arp_reply(PEER_IP, mac, LOCAL_IP, LOCAL_MAC), millis)
    }

    fn deliver_reply(
        &mut self,
        pool: &Arc<MemPool>,
        bytes: &[u8],
        millis: i64,
    ) -> dpdk_net::Result<()> {
        self.port.rx[0]
            .enqueue(Packet::new(pool, bytes)?)
            .map_err(|_| "Queue 0 is full while delivering an ARP reply")?;
        assert!(self.port.rx[1].is_empty(), "No wire ARP may reach queue 1");
        self.queues[0].poll(millis);
        self.queues[1].poll(millis);
        self.assert_rings_empty();
        Ok(())
    }

    fn probe(&mut self, millis: i64) -> dpdk_net::Result<Vec<u8>> {
        self.probe_on(1, millis)
    }

    fn probe_on(&mut self, queue: usize, millis: i64) -> dpdk_net::Result<Vec<u8>> {
        let handle = self.queues[queue].connect(millis)?;
        self.queues[queue].poll(millis);
        let packet = self.port.tx[queue]
            .dequeue()
            .ok_or("Missing TCP or ARP during the probe")?;
        let bytes = packet.mbuf.data().to_vec();
        drop(packet);
        self.queues[queue].sockets.remove(handle);
        self.assert_rings_empty();
        Ok(bytes)
    }

    fn assert_rings_empty(&self) {
        assert!(
            self.port
                .rx
                .iter()
                .chain(&self.port.tx)
                .all(|ring| ring.is_empty()),
            "Unexpected wire traffic could mask neighbor-cache behavior"
        );
    }
}

fn arp_reply(
    peer_ip: Ipv4Address,
    peer_mac: EthernetAddress,
    target_ip: Ipv4Address,
    target_mac: EthernetAddress,
) -> [u8; 42] {
    let mut bytes = [0; 42];
    let mut ethernet = EthernetFrame::new_unchecked(&mut bytes[..]);
    ethernet.set_src_addr(peer_mac);
    ethernet.set_dst_addr(target_mac);
    ethernet.set_ethertype(EthernetProtocol::Arp);
    ArpRepr::EthernetIpv4 {
        operation: ArpOperation::Reply,
        source_hardware_addr: peer_mac,
        source_protocol_addr: peer_ip,
        target_hardware_addr: target_mac,
        target_protocol_addr: target_ip,
    }
    .emit(&mut ArpPacket::new_unchecked(ethernet.payload_mut()));
    bytes
}

fn assert_syn(bytes: &[u8], mac: EthernetAddress) -> dpdk_net::Result<()> {
    let ethernet = EthernetFrame::new_checked(bytes)?;
    assert_eq!(
        ethernet.ethertype(),
        EthernetProtocol::Ipv4,
        "Expected TCP using the shared mapping, not renewed ARP discovery"
    );
    assert_eq!(ethernet.src_addr(), LOCAL_MAC);
    assert_eq!(ethernet.dst_addr(), mac, "Probe used a stale peer MAC");
    let ipv4 = Ipv4Packet::new_checked(ethernet.payload())?;
    assert_eq!(ipv4.src_addr(), LOCAL_IP);
    assert_eq!(ipv4.dst_addr(), PEER_IP);
    assert_eq!(ipv4.next_header(), IpProtocol::Tcp);
    let tcp = TcpPacket::new_checked(ipv4.payload())?;
    assert_eq!(tcp.src_port(), LOCAL_PORT);
    assert_eq!(tcp.dst_port(), PEER_PORT);
    assert!(tcp.syn());
    Ok(())
}

fn assert_discovery(bytes: &[u8]) -> dpdk_net::Result<()> {
    let ethernet = EthernetFrame::new_checked(bytes)?;
    assert_eq!(
        ethernet.ethertype(),
        EthernetProtocol::Arp,
        "The unrefreshed neighbor entry should have expired"
    );
    let arp = ArpPacket::new_checked(ethernet.payload())?;
    assert_eq!(arp.operation(), ArpOperation::Request);
    assert_eq!(arp.target_protocol_addr(), &PEER_IP.octets());
    Ok(())
}

fn same_mac_refresh(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    // Negative control: the original entry must really expire before the probe.
    {
        let mut queues = ArpQueues::new("arp_expire", pool)?;
        queues.learn(pool, OLD_MAC, 0)?;
        assert_discovery(&queues.probe(61_000)?)?;
    }
    let mut queues = ArpQueues::new("arp_refresh", pool)?;
    queues.learn(pool, OLD_MAC, 0)?;
    queues.learn(pool, OLD_MAC, 30_000)?;
    assert_syn(&queues.probe(61_000)?, OLD_MAC)?;
    // Sending a SYN does not itself refresh the neighbor's lifetime.
    assert_discovery(&queues.probe(91_000)?)?;
    Ok(())
}

fn unrelated_reply_does_not_revive_expired_neighbor(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut queues = ArpQueues::new("arp_unrelated", pool)?;
    queues.learn(pool, OLD_MAC, 0)?;
    queues.deliver_reply(
        pool,
        &arp_reply(Ipv4Address::new(10, 78, 0, 3), NEW_MAC, LOCAL_IP, LOCAL_MAC),
        61_000,
    )?;
    assert_discovery(&queues.probe(61_000)?)?;
    Ok(())
}

fn rejected_originals_cannot_become_accepted_copies(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut malformed = arp_reply(PEER_IP, OLD_MAC, LOCAL_IP, LOCAL_MAC);
    malformed[18] = 5;
    for (name, reply) in [
        (
            "arp_bad_target",
            arp_reply(PEER_IP, OLD_MAC, Ipv4Address::new(10, 78, 0, 99), LOCAL_MAC),
        ),
        (
            "arp_bad_dest",
            arp_reply(PEER_IP, OLD_MAC, LOCAL_IP, NEW_MAC),
        ),
        ("arp_bad_header", malformed),
    ] {
        let mut queues = ArpQueues::new(name, pool)?;
        queues.deliver_reply(pool, &reply, 0)?;
        assert_discovery(&queues.probe(1_000)?)?;
    }
    Ok(())
}

fn saturation_keeps_network_rx_moving(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut queues = ArpQueues::new("arp_saturate", pool)?;
    let available = pool.avail_count();
    for index in 0..=ARP_INBOX_CAPACITY {
        queues.port.rx[0]
            .enqueue(Packet::new(
                pool,
                &arp_reply(
                    Ipv4Address::new(10, 78, 0, u8::try_from(index + 10)?),
                    OLD_MAC,
                    LOCAL_IP,
                    LOCAL_MAC,
                ),
            )?)
            .map_err(|_| "Queue zero rejected a saturation reply")?;
        queues.queues[0].poll(0);
    }
    assert_eq!(queues.queues[0].device.arp_stats().unwrap().overflow, 1);
    assert_eq!(
        pool.avail_count(),
        available,
        "Queued copies must not retain or allocate mbufs"
    );
    let mut marker = [0; 42];
    marker[12..14].copy_from_slice(&0x88b5u16.to_be_bytes());
    queues.port.rx[1]
        .enqueue(Packet::new(pool, &marker)?)
        .map_err(|_| "Queue one rejected the network progress marker")?;
    let mut network_position = None;
    let mut received = 0;
    for index in 0..=ARP_INBOX_CAPACITY {
        let (rx, _tx) = queues.queues[1]
            .device
            .receive(Instant::from_millis(0))
            .ok_or("RX stopped before draining the copied replies and network marker")?;
        rx.consume(|bytes| {
            if bytes == marker {
                assert!(network_position.replace(index).is_none());
            }
        });
        received += 1;
    }
    assert_eq!(received, ARP_INBOX_CAPACITY + 1);
    assert!(
        network_position.is_some_and(|index| index <= 1),
        "Copied ARP must alternate with pending network traffic"
    );
    assert!(
        queues.queues[1]
            .device
            .receive(Instant::from_millis(0))
            .is_none()
    );
    assert_eq!(pool.avail_count(), available);
    queues.learn(pool, NEW_MAC, 1_000)?;
    assert_syn(&queues.probe(1_001)?, NEW_MAC)?;
    Ok(())
}

fn nonzero_producer(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut queues = ArpQueues::with_producer("arp_nonzero", pool, 1)?;
    // A misplaced reply is learned locally, never sent back to the producer.
    queues.learn(pool, OLD_MAC, 0)?;
    assert_eq!(
        queues.queues[0]
            .device
            .arp_stats()
            .unwrap()
            .unexpected_queue,
        1
    );
    assert_syn(&queues.probe_on(0, 1_000)?, OLD_MAC)?;
    assert_discovery(&queues.probe_on(1, 1_000)?)?;

    for (millis, replies) in [(2_000, &[OLD_MAC, NEW_MAC][..]), (32_000, &[NEW_MAC][..])] {
        for &mac in replies {
            queues.port.rx[1]
                .enqueue(Packet::new(
                    pool,
                    &arp_reply(PEER_IP, mac, LOCAL_IP, LOCAL_MAC),
                )?)
                .map_err(|_| "Queue 1 rejected an ARP reply")?;
        }
        queues.queues[1].poll(millis);
        queues.queues[0].poll(millis);
        assert_syn(&queues.probe_on(0, millis + 1)?, NEW_MAC)?;
    }
    assert_syn(&queues.probe_on(0, 63_000)?, NEW_MAC)?;
    assert_discovery(&queues.probe_on(0, 93_000)?)?;
    Ok(())
}

fn replies_in_one_burst_keep_wire_order(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut queues = ArpQueues::new("arp_ordered", pool)?;
    for mac in [OLD_MAC, NEW_MAC] {
        queues.port.rx[0]
            .enqueue(Packet::new(
                pool,
                &arp_reply(PEER_IP, mac, LOCAL_IP, LOCAL_MAC),
            )?)
            .map_err(|_| "Queue zero rejected an ordered reply")?;
    }
    queues.queues[0].poll(0);
    queues.queues[1].poll(0);
    assert_syn(&queues.probe(1_000)?, NEW_MAC)?;
    Ok(())
}

fn pump_peer(
    queues: &ArpQueues,
    peer_port: &RingPort,
    expected_mac: EthernetAddress,
) -> dpdk_net::Result<()> {
    for (queue, ring) in queues.port.tx.iter().enumerate() {
        while let Some(packet) = ring.dequeue() {
            let ethernet = EthernetFrame::new_checked(packet.mbuf.data())?;
            if ethernet.ethertype() == EthernetProtocol::Ipv4 {
                assert_eq!(queue, 1, "Only queue 1 owns the TCP connection");
                assert_eq!(ethernet.dst_addr(), expected_mac);
            }
            peer_port.rx[0]
                .enqueue(packet)
                .map_err(|_| "Peer RX ring is full")?;
        }
    }
    while let Some(packet) = peer_port.tx[0].dequeue() {
        let ethernet = EthernetFrame::new_checked(packet.mbuf.data())?;
        let queue = match ethernet.ethertype() {
            EthernetProtocol::Arp => 0,
            EthernetProtocol::Ipv4 => 1,
            protocol => return Err(format!("Unexpected peer protocol: {protocol}").into()),
        };
        queues.port.rx[queue]
            .enqueue(packet)
            .map_err(|_| "Server RX ring is full")?;
    }
    Ok(())
}

fn mac_replacement(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut queues = ArpQueues::new("arp_replace", pool)?;
    queues.learn(pool, OLD_MAC, 0)?;
    assert_syn(&queues.probe(1_000)?, OLD_MAC)?;
    queues.learn(pool, NEW_MAC, 30_000)?;

    let mut peer_port = RingPort::new("arp_peer", 1, 64, pool, Some(pool))?;
    peer_port.start(pool)?;
    let mut peer = Endpoint::new(device(&peer_port, 0, pool), PEER_IP, NEW_MAC);
    let mut listener = tcp_socket();
    listener.listen(PEER_PORT)?;
    let peer_handle = peer.sockets.add(listener);
    let local_handle = queues.queues[1].connect(31_000)?;
    queues.queues[1].poll(31_000);
    let syn = queues.port.tx[1]
        .dequeue()
        .ok_or("Queue 1 did not transmit after MAC replacement")?;
    // Check before peer traffic can incidentally refresh the server's mapping.
    assert_syn(syn.mbuf.data(), NEW_MAC)?;
    peer_port.rx[0]
        .enqueue(syn)
        .map_err(|_| "Peer rejected the initial SYN")?;

    let message = b"ARP replacement echo";
    let mut peer_request = vec![0; message.len()];
    let mut response = vec![0; message.len()];
    let mut peer_received = 0;
    let mut local_received = 0;
    let mut sent = false;
    let mut echoed = false;
    let mut closing = false;
    for step in 0..512 {
        let millis = 31_000 + step * 10;
        queues.queues[0].poll(millis);
        queues.queues[1].poll(millis);
        peer.poll(millis);
        pump_peer(&queues, &peer_port, NEW_MAC)?;

        {
            let socket = queues.queues[1]
                .sockets
                .get_mut::<tcp::Socket>(local_handle);
            if !sent && socket.state() == tcp::State::Established {
                assert_eq!(socket.send_slice(message)?, message.len());
                sent = true;
            }
            if socket.can_recv() {
                local_received += socket.recv_slice(&mut response[local_received..])?;
            }
        }
        {
            let socket = peer.sockets.get_mut::<tcp::Socket>(peer_handle);
            if socket.can_recv() {
                peer_received += socket.recv_slice(&mut peer_request[peer_received..])?;
            }
            if !echoed && peer_received == message.len() {
                assert_eq!(peer_request, message);
                assert_eq!(socket.send_slice(&peer_request)?, message.len());
                echoed = true;
            }
        }
        if !closing && local_received == message.len() {
            assert_eq!(response, message);
            queues.queues[1]
                .sockets
                .get_mut::<tcp::Socket>(local_handle)
                .close();
            peer.sockets.get_mut::<tcp::Socket>(peer_handle).close();
            closing = true;
        }
        if closing
            && [
                queues.queues[1]
                    .sockets
                    .get::<tcp::Socket>(local_handle)
                    .state(),
                peer.sockets.get::<tcp::Socket>(peer_handle).state(),
            ]
            .iter()
            .all(|state| matches!(state, tcp::State::Closed | tcp::State::TimeWait))
            && queues
                .port
                .rx
                .iter()
                .chain(&queues.port.tx)
                .all(|ring| ring.is_empty())
            && peer_port
                .rx
                .iter()
                .chain(&peer_port.tx)
                .all(|ring| ring.is_empty())
        {
            return Ok(());
        }
    }
    Err(format!(
        "MAC replacement exchange did not complete: sent={sent}, echoed={echoed}, \
         received={local_received}, closing={closing}"
    )
    .into())
}

#[test]
fn multiqueue_arp_updates() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(20))?;
    let name = format!("arp_{}", std::process::id());
    let _eal = init_eal(&name, 2)?;
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(511)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let ports_before = EthDev::count_avail();

    mac_replacement(&pool)?;
    assert_eq!(
        pool.avail_count(),
        available,
        "MAC replacement leaked mbufs"
    );
    assert_eq!(EthDev::count_avail(), ports_before);
    same_mac_refresh(&pool)?;
    assert_eq!(pool.avail_count(), available, "ARP refresh leaked mbufs");
    assert_eq!(EthDev::count_avail(), ports_before);
    unrelated_reply_does_not_revive_expired_neighbor(&pool)?;
    rejected_originals_cannot_become_accepted_copies(&pool)?;
    saturation_keeps_network_rx_moving(&pool)?;
    replies_in_one_burst_keep_wire_order(&pool)?;
    nonzero_producer(&pool)?;
    assert_eq!(pool.avail_count(), available, "ARP transport leaked mbufs");
    assert_eq!(EthDev::count_avail(), ports_before);
    Ok(())
}
