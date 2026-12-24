//! Reactor-local TCP allocation through the public socket and bridge APIs.

use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::{ArpFanout, DpdkDevice};
use dpdk_net::runtime::{Reactor, TcpPortRegistry, UdpPortRegistry};
use dpdk_net::socket::{ConnectError, ListenError, TcpListener, TcpStream, UdpSocket};
use dpdk_net_test::eal::init_eal;
use dpdk_net_test::ring::{Packet, RingPort};
use dpdk_net_test::util::build_arp_reply;
use dpdk_net_test::watchdog::Watchdog;
use dpdk_net_util::bridge::{BridgeError, DpdkBridge};
use smoltcp::iface::{Config, Interface};
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress, IpCidr, IpEndpoint, IpProtocol,
    Ipv4Address, Ipv4Packet, TcpPacket,
};
use std::cell::Cell;
use std::future::{Future, poll_fn};
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

const LOCAL_IP: Ipv4Address = Ipv4Address::new(10, 79, 0, 1);
const PEER_IP: Ipv4Address = Ipv4Address::new(10, 79, 0, 2);
const LOCAL_MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 1]);
const PEER_MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 2]);
const FIRST_PORT: u16 = 49152;

async fn next_syn(port: &RingPort) -> u16 {
    for _ in 0..100 {
        while let Some(packet) = port.tx[0].dequeue() {
            let ethernet = EthernetFrame::new_checked(packet.mbuf.data()).unwrap();
            if ethernet.ethertype() != EthernetProtocol::Ipv4 {
                continue;
            }
            let ipv4 = Ipv4Packet::new_checked(ethernet.payload()).unwrap();
            if ipv4.next_header() != IpProtocol::Tcp {
                continue;
            }
            let tcp = TcpPacket::new_checked(ipv4.payload()).unwrap();
            if tcp.syn() && !tcp.ack() {
                assert_eq!(ipv4.src_addr(), LOCAL_IP);
                assert_eq!(ipv4.dst_addr(), PEER_IP);
                assert_eq!(tcp.dst_port(), 8080);
                return tcp.src_port();
            }
        }
        tokio::task::yield_now().await;
    }
    panic!("TCP SYN was not transmitted");
}

async fn multiqueue_active_opens_are_rejected(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    for with_fanout in [false, true] {
        let name = format!("guard_{}_{with_fanout}", std::process::id());
        let available = pool.avail_count();
        let mut port = RingPort::new(&name, 2, 128, pool, Some(pool))?;
        port.start(pool)?;
        assert_eq!(port.dev.info()?.nb_rx_queues, 2);
        let endpoints = if with_fanout {
            ArpFanout::new(&[0, 1])?
                .into_iter()
                .map(Some)
                .collect::<Vec<_>>()
        } else {
            vec![None, None]
        };
        let (bridge, workers) = DpdkBridge::pair();
        let mut listeners = Vec::new();
        let mut tasks = Vec::new();
        let mut cancels = Vec::new();
        for (queue, endpoint) in endpoints.into_iter().enumerate() {
            let queue = u16::try_from(queue)?;
            let mut device = DpdkDevice::new(
                RxQueue::new(port.dev.port_id(), queue),
                TxQueue::new(port.dev.port_id(), queue),
                pool.clone(),
                1500,
                2048,
            );
            if let Some(endpoint) = endpoint {
                device = device.with_arp_fanout(endpoint)?;
            }
            let mut iface = Interface::new(
                Config::new(LOCAL_MAC.into()),
                &mut device,
                Instant::from(std::time::Instant::now()),
            );
            iface.update_ip_addrs(|addresses| {
                addresses.push(IpCidr::new(LOCAL_IP.into(), 24)).unwrap();
            });
            let reactor = Reactor::new(device, iface);
            let handle = reactor.handle();
            assert_eq!(
                UdpSocket::connect(
                    &handle,
                    IpEndpoint::new(PEER_IP.into(), 9000),
                    usize::MAX,
                    usize::MAX,
                    usize::MAX,
                )
                .err()
                .unwrap()
                .kind(),
                std::io::ErrorKind::Unsupported,
            );
            for local_port in [0, FIRST_PORT] {
                assert!(matches!(
                    TcpStream::connect(
                        &handle,
                        PEER_IP.into(),
                        8080,
                        local_port,
                        usize::MAX,
                        usize::MAX,
                    ),
                    Err(ConnectError::Unsupported)
                ));
            }
            listeners.push(TcpListener::bind(&handle, 8080, 64, 64)?);
            workers.spawn(&handle);
            let cancel = Rc::new(Cell::new(false));
            tasks.push(tokio::task::spawn_local(reactor.run(cancel.clone())));
            cancels.push(cancel);
        }
        for _ in 0..2 {
            let error = match bridge.connect(PEER_IP.into(), 8080).await {
                Ok(_) => panic!("Multi-queue bridge connect unexpectedly succeeded"),
                Err(error) => error,
            };
            assert!(matches!(
                error,
                BridgeError::Connect(ConnectError::Unsupported)
            ));
            assert_eq!(
                std::io::Error::from(error).kind(),
                std::io::ErrorKind::Unsupported
            );
        }
        drop((listeners, bridge, workers));
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        for cancel in cancels {
            cancel.set(true);
        }
        for task in tasks {
            task.await?;
        }
        assert!(port.rx.iter().chain(&port.tx).all(|ring| ring.is_empty()));
        port.close()?;
        assert_eq!(
            pool.avail_count(),
            available,
            "Rejected connect leaked mbufs"
        );
    }
    Ok(())
}

fn local_stack(port: &RingPort, pool: &Arc<MemPool>) -> (DpdkDevice, Interface) {
    let mut device = DpdkDevice::new(
        RxQueue::new(port.dev.port_id(), 0),
        TxQueue::new(port.dev.port_id(), 0),
        pool.clone(),
        1500,
        2048,
    );
    let mut iface = Interface::new(
        Config::new(LOCAL_MAC.into()),
        &mut device,
        Instant::from(std::time::Instant::now()),
    );
    iface.update_ip_addrs(|addresses| {
        addresses.push(IpCidr::new(LOCAL_IP.into(), 24)).unwrap();
    });
    (device, iface)
}

async fn nodelay_controls_unacknowledged_writes(
    port: &RingPort,
    pool: &Arc<MemPool>,
) -> dpdk_net::Result<()> {
    let (device, iface) = local_stack(port, pool);
    let mut reactor = Reactor::new(device, iface);
    let handle = reactor.handle();
    let mut listener = TcpListener::bind(&handle, 8080, 4096, 4096)?;
    let client = TcpStream::connect(&handle, LOCAL_IP.into(), 8080, 0, 4096, 4096)?;
    let now = Instant::from(std::time::Instant::now());
    for _ in 0..16 {
        reactor.poll_turn(now);
        while let Some(packet) = port.tx[0].dequeue() {
            port.rx[0].enqueue(packet).map_err(|_| "Loopback RX full")?;
        }
    }
    assert!(client.is_connected());
    assert!(
        listener
            .states()
            .contains(&smoltcp::socket::tcp::State::Established)
    );
    let server = listener.accept().await?;

    // Stop looping packets back so the first small segment stays unacknowledged.
    server.send(b"a").await?;
    reactor.poll_turn(now);
    assert!(port.tx[0].dequeue().is_some());
    server.send(b"b").await?;
    reactor.poll_turn(now);
    assert!(port.tx[0].is_empty());

    server.set_nodelay(true)?;
    reactor.poll_turn(now);
    let packet = port.tx[0]
        .dequeue()
        .ok_or("TCP_NODELAY did not release the pending write")?;
    let frame = EthernetFrame::new_checked(packet.mbuf.data())?;
    let ip = Ipv4Packet::new_checked(frame.payload())?;
    assert_eq!(TcpPacket::new_checked(ip.payload())?.payload(), b"b");

    server.set_nodelay(false)?;
    server.send(b"c").await?;
    reactor.poll_turn(now);
    assert!(port.tx[0].is_empty());
    handle.abort_sockets();
    assert_eq!(
        server.set_nodelay(true).unwrap_err().kind(),
        std::io::ErrorKind::NotConnected
    );
    Ok(())
}

fn either_registry_stops_reactor(port: &RingPort, pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    for close_tcp in [true, false] {
        let (device, iface) = local_stack(port, pool);
        let tcp = TcpPortRegistry::new(port.dev.port_id(), LOCAL_IP, 1)?;
        let udp = UdpPortRegistry::new(port.dev.port_id(), LOCAL_IP, 1)?;
        let reactor =
            Reactor::new_with_tcp_ports(device, iface, tcp.clone())?.with_udp_ports(udp.clone())?;
        let handle = reactor.handle();
        let mut run = std::pin::pin!(reactor.run(Rc::new(Cell::new(false))));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(!handle.group_closed());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        if close_tcp {
            tcp.close();
        } else {
            udp.close();
        }
        assert!(handle.group_closed());
        assert!(run.as_mut().poll(&mut cx).is_ready());
    }
    Ok(())
}

#[test]
fn tcp_ports_and_bridge_cancellation() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(20))?;
    let name = format!("ports_{}", std::process::id());
    let _eal = init_eal(&name, 1)?;
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(511)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let mut port = RingPort::new(&name, 1, 128, &pool, Some(&pool))?;
    port.start(&pool)?;
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    runtime.block_on(nodelay_controls_unacknowledged_writes(&port, &pool))?;
    either_registry_stops_reactor(&port, &pool)?;
    let (device, iface) = local_stack(&port, &pool);
    port.rx[0]
        .enqueue(Packet::new(
            &pool,
            &build_arp_reply(LOCAL_MAC.0, LOCAL_IP.octets(), PEER_MAC.0, PEER_IP.octets()),
        )?)
        .map_err(|_| "ARP fixture ring is full")?;

    let reactor = Reactor::new(device, iface);
    let handle = reactor.handle();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let cancel = Rc::new(Cell::new(false));
        let reactor_task = tokio::task::spawn_local(reactor.run(cancel.clone()));
        let remote = IpAddress::Ipv4(PEER_IP);
        let connect = |local_port| TcpStream::connect(&handle, remote, 8080, local_port, 64, 64);
        let listen = |local_port| TcpListener::bind(&handle, local_port, 64, 64);

        let listener = listen(FIRST_PORT).unwrap();
        assert!(matches!(listen(FIRST_PORT), Err(ListenError::AddrInUse)));
        assert!(matches!(connect(FIRST_PORT), Err(ConnectError::AddrInUse)));
        let udp = UdpSocket::bind(&handle, FIRST_PORT + 1, 1, 1, 64).unwrap();
        let peer = IpEndpoint::new(remote, 9000);
        let connected = UdpSocket::connect(&handle, peer, 1, 1, 64).unwrap();
        assert_eq!(connected.endpoint().port, FIRST_PORT);
        assert_eq!(connected.peer_endpoint(), Some(peer));
        assert!(
            connected
                .send_to(b"wrong", IpEndpoint::new(remote, 9001))
                .await
                .is_err()
        );
        assert!(connected.send(&[0; 65]).await.is_err());
        connected.close();
        assert_eq!(connected.peer_endpoint(), None);
        drop(UdpSocket::bind(&handle, FIRST_PORT, 1, 1, 64).unwrap());
        drop(connected);
        let first = connect(0).unwrap();
        assert_eq!(next_syn(&port).await, FIRST_PORT + 1);
        assert!(matches!(
            connect(FIRST_PORT + 1),
            Err(ConnectError::AddrInUse)
        ));
        assert!(matches!(
            listen(FIRST_PORT + 1),
            Err(ListenError::AddrInUse)
        ));

        let second = connect(0).unwrap();
        assert_eq!(next_syn(&port).await, FIRST_PORT + 2);
        assert!(matches!(
            TcpStream::connect(&handle, remote, 0, FIRST_PORT + 3, 64, 64),
            Err(ConnectError::Unaddressable)
        ));
        drop(listen(FIRST_PORT + 3).unwrap());

        let mut waiting = Box::pin(second.wait_connected());
        poll_fn(|cx| {
            assert!(waiting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(waiting);
        assert!(matches!(
            listen(FIRST_PORT + 2),
            Err(ListenError::AddrInUse)
        ));
        second.abort();
        drop(second);
        assert!(matches!(
            listen(FIRST_PORT + 2),
            Err(ListenError::AddrInUse)
        ));
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        drop(listen(FIRST_PORT + 2).unwrap());

        let (bridge, workers) = DpdkBridge::pair();
        workers.spawn(&handle);
        for expected in [FIRST_PORT + 3, FIRST_PORT + 4] {
            let mut connecting = Box::pin(bridge.connect(remote, 8080));
            poll_fn(|cx| {
                assert!(connecting.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            assert_eq!(next_syn(&port).await, expected);
            drop(connecting);
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            drop(listen(expected).unwrap());
        }
        for _ in 0..4 {
            let listener = bridge
                .listen(FIRST_PORT + 5)
                .await
                .expect("Dropped idle bridge listener must allow rebinding");
            drop(listener);
        }
        drop((first, listener, udp, workers, bridge));
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        cancel.set(true);
        reactor_task.await.unwrap();
    });
    drop(local);
    while port.tx[0].dequeue().is_some() {}
    while port.rx[0].dequeue().is_some() {}
    port.close()?;
    assert!(matches!(
        TcpStream::connect(&handle, PEER_IP.into(), 8080, 0, usize::MAX, usize::MAX,),
        Err(ConnectError::InvalidState)
    ));
    let mut device = DpdkDevice::new(
        RxQueue::new(port.dev.port_id(), 0),
        TxQueue::new(port.dev.port_id(), 0),
        pool.clone(),
        1500,
        2048,
    );
    let iface = Interface::new(
        Config::new(LOCAL_MAC.into()),
        &mut device,
        Instant::from(std::time::Instant::now()),
    );
    let query_reactor = Reactor::new(device, iface);
    assert!(matches!(
        TcpStream::connect(
            &query_reactor.handle(),
            PEER_IP.into(),
            8080,
            0,
            usize::MAX,
            usize::MAX,
        ),
        Err(ConnectError::Device(_))
    ));
    drop(query_reactor);
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, multiqueue_active_opens_are_rejected(&pool))?;
    drop(local);
    assert_eq!(pool.avail_count(), available, "TCP allocation leaked mbufs");
    Ok(())
}
