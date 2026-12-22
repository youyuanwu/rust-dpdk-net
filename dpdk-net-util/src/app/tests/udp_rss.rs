use super::*;
use dpdk_net::socket::{MAX_UDP_DATAGRAM_SIZE, UdpSocket};
use smoltcp::socket::udp;
use smoltcp::wire::{IpEndpoint, UdpPacket};
use std::collections::BTreeSet;
use std::os::unix::net::UnixDatagram;
use std::task::Poll;

const SERVICE: u16 = 9000;
const ROUTED: Ipv4Address = Ipv4Address::new(10, 78, 0, 2);
const RETA: [u16; 8] = [1, 1, 0, 1, 0, 0, 0, 1];
const ROUNDS: usize = (1024 * 1024usize).div_ceil(MAX_UDP_DATAGRAM_SIZE);

fn reply_queue(remote: Ipv4Address, port: u16) -> u16 {
    tcp_rss::reference_reply_queue(&RSS_KEY_40, &RETA, remote, SERVICE, SERVER, port)
}

struct Fabric {
    client: Arc<RingPort>,
    peer: Arc<RingPort>,
    ports: [BTreeSet<u16>; 2],
    bytes: [usize; 2],
    datagrams: [usize; 2],
    interrupts: Vec<UnixDatagram>,
}

impl Fabric {
    fn pump(&mut self) -> dpdk_net::Result<()> {
        for (queue, ring) in self.client.tx.iter().enumerate() {
            while let Some(packet) = ring.dequeue() {
                let ethernet = EthernetFrame::new_checked(packet.mbuf.data())?;
                if ethernet.ethertype() == EthernetProtocol::Ipv4 {
                    let ip = Ipv4Packet::new_checked(ethernet.payload())?;
                    assert_eq!(ip.next_header(), IpProtocol::Udp);
                    let udp = UdpPacket::new_checked(ip.payload())?;
                    assert_eq!(ip.src_addr(), SERVER);
                    assert_eq!(udp.dst_port(), SERVICE);
                    assert_eq!(reply_queue(ip.dst_addr(), udp.src_port()), queue as u16);
                    self.ports[queue].insert(udp.src_port());
                    self.bytes[queue] += udp.payload().len();
                    self.datagrams[queue] += 1;
                }
                self.peer.rx[0]
                    .enqueue(packet)
                    .map_err(|_| "UDP peer RX full")?;
            }
        }
        while let Some(packet) = self.peer.tx[0].dequeue() {
            let ethernet = EthernetFrame::new_checked(packet.mbuf.data())?;
            let queue = if ethernet.ethertype() == EthernetProtocol::Arp {
                0
            } else {
                let ip = Ipv4Packet::new_checked(ethernet.payload())?;
                let udp = UdpPacket::new_checked(ip.payload())?;
                assert_eq!(ip.dst_addr(), SERVER);
                reply_queue(ip.src_addr(), udp.dst_port()) as usize
            };
            self.client.rx[queue]
                .enqueue(packet)
                .map_err(|_| "UDP client RX full")?;
            if let Some(interrupt) = self.interrupts.get(queue) {
                interrupt.send(&[1])?;
            }
        }
        Ok(())
    }

    fn run(
        mut self,
        pool: Arc<MemPool>,
        remote: Ipv4Address,
        finished: Arc<AtomicBool>,
    ) -> dpdk_net::Result<()> {
        let mut device = DpdkDevice::new(
            RxQueue::new(self.peer.dev.port_id(), 0),
            TxQueue::new(self.peer.dev.port_id(), 0),
            pool,
            1500,
            2048,
        );
        let mut iface = Interface::new(
            Config::new(EthernetAddress([2, 0, 0, 0, 0, 2]).into()),
            &mut device,
            Instant::from(WallInstant::now()),
        );
        iface.update_ip_addrs(|addresses| {
            addresses.push(IpCidr::new(PEER.into(), 24)).unwrap();
            if remote != PEER {
                addresses.push(IpCidr::new(remote.into(), 32)).unwrap();
            }
        });
        let mut sockets = SocketSet::new(vec![]);
        let mut socket = udp::Socket::new(
            udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 32], vec![0; 32 * 1472]),
            udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 32], vec![0; 32 * 1472]),
        );
        socket.bind(SERVICE)?;
        let handle = sockets.add(socket);
        let deadline = WallInstant::now() + Duration::from_secs(15);
        while !finished.load(Ordering::Acquire) {
            if WallInstant::now() >= deadline {
                return Err("UDP RSS fabric deadline exceeded".into());
            }
            self.pump()?;
            iface.poll(Instant::from(WallInstant::now()), &mut device, &mut sockets);
            let socket = sockets.get_mut::<udp::Socket>(handle);
            while socket.can_recv() && socket.can_send() {
                let (data, metadata) = socket.recv()?;
                let data = data.to_vec();
                socket.send_slice(&data, metadata)?;
            }
            self.pump()?;
            std::thread::yield_now();
        }
        self.pump()?;
        assert!(self.ports.iter().all(|ports| ports.len() == 4));
        assert!(self.ports[0].is_disjoint(&self.ports[1]));
        assert!(
            self.bytes
                .iter()
                .all(|bytes| *bytes == 4 * (ROUNDS * 1472 + 8))
        );
        assert!(
            self.datagrams
                .iter()
                .all(|count| *count == 4 * (ROUNDS + 3))
        );
        Ok(())
    }
}

pub(super) fn clients_follow_udp_reverse_tuples(
    routed: bool,
    adaptive: bool,
) -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(20))?;
    let remote = if routed { ROUTED } else { PEER };
    if routed {
        assert!(
            (49152..=u16::MAX).any(|port| reply_queue(remote, port) != reply_queue(PEER, port))
        );
    }
    let name = format!("ur{}{}", std::process::id(), u8::from(routed));
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(4095)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let mut client = RingPort::new(&name, 2, 256, &pool, Some(&pool))?;
    client.start(&pool)?;
    let mut signals = Vec::new();
    let mut interrupts = Vec::new();
    if adaptive {
        for _ in 0..2 {
            let (interrupt, signal) = Interrupt::ring(std::num::NonZeroU32::new(3).unwrap())?;
            signal.set_write_timeout(Some(Duration::from_secs(2)))?;
            signals.push(signal);
            interrupts.push(interrupt);
        }
    }
    let workers = PreparedWorkers {
        port_id: client.dev.port_id(),
        pool: pool.clone(),
        mac: EthernetAddress(client.dev.mac_addr()?.addr_bytes),
        ip: SERVER,
        gateway: PEER,
        lcores: Lcore::all().collect(),
        interrupts: adaptive.then_some(interrupts),
        fragments: None,
        tcp_rss: None,
        udp_rss: Some(UdpRssPolicy::for_software_test(
            client.dev.port_id(),
            SERVER,
            &RSS_KEY_40,
            RETA.to_vec(),
            2,
        )?),
    };
    let mut peer = RingPort::new(&format!("{name}_peer"), 1, 256, &pool, Some(&pool))?;
    peer.start(&pool)?;
    let client = Arc::new(client);
    let peer = Arc::new(peer);
    let finished = Arc::new(AtomicBool::new(false));
    let controller = {
        let fabric = Fabric {
            client: client.clone(),
            peer: peer.clone(),
            ports: Default::default(),
            bytes: [0; 2],
            datagrams: [0; 2],
            interrupts: signals,
        };
        let pool = pool.clone();
        let finished = finished.clone();
        std::thread::spawn(move || fabric.run(pool, remote, finished))
    };
    let registered = Arc::new(AtomicUsize::new(0));
    let result = DpdkApp::run_prepared(workers, move |ctx| {
        let registered = registered.clone();
        async move {
            let endpoint = IpEndpoint::new(remote.into(), SERVICE);
            let _service = UdpSocket::bind(&ctx.reactor, 49152, 1, 1, 64).unwrap();
            for bad in [
                IpEndpoint::new(remote.into(), 0),
                IpEndpoint::new(Ipv4Address::new(224, 0, 0, 1).into(), SERVICE),
                IpEndpoint::new(Ipv4Address::new(10, 77, 0, 255).into(), SERVICE),
            ] {
                assert_eq!(
                    UdpSocket::connect(&ctx.reactor, bad, 1, 1, 64)
                        .err()
                        .unwrap()
                        .kind(),
                    std::io::ErrorKind::InvalidInput,
                );
            }
            let cancelled = UdpSocket::connect(&ctx.reactor, endpoint, 1, 1, 64).unwrap();
            let cancelled_port = cancelled.endpoint().port;
            cancelled.send(b"queued").await.unwrap();
            let mut pending = Box::pin(cancelled.send(b"cancelled"));
            std::future::poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            drop(pending);
            cancelled.close();
            let rebound = UdpSocket::bind(&ctx.reactor, cancelled_port, 1, 1, 64).unwrap();
            drop((cancelled, rebound));
            let sockets: Vec<_> = (0..4)
                .map(|_| UdpSocket::connect(&ctx.reactor, endpoint, 4, 4, 1472).unwrap())
                .collect();
            let _tcp = TcpListener::bind(&ctx.reactor, sockets[0].endpoint().port, 64, 64).unwrap();
            assert!(UdpSocket::bind(&ctx.reactor, sockets[0].endpoint().port, 1, 1, 64).is_err());
            assert!(
                sockets[0]
                    .send_to(b"foreign", IpEndpoint::new(remote.into(), SERVICE + 1))
                    .await
                    .is_err()
            );
            registered.fetch_add(1, Ordering::AcqRel);
            while registered.load(Ordering::Acquire) != 2 {
                tokio::task::yield_now().await;
            }
            if adaptive {
                // No peer traffic yet. Local timers must wake sleeping workers
                // without a background task repeatedly polling the application.
                let mut polls = 0;
                let mut timer = std::pin::pin!(tokio::time::sleep(Duration::from_millis(20)));
                std::future::poll_fn(|cx| {
                    polls += 1;
                    timer.as_mut().poll(cx)
                })
                .await;
                assert!(polls < 32, "Worker spun through {polls} idle polls");
            }
            let mut tasks = tokio::task::JoinSet::new();
            for (index, socket) in sockets.into_iter().enumerate() {
                let owner = ctx.queue_id;
                tasks.spawn_local(async move {
                    let local = socket.endpoint().port;
                    assert_ne!(local, 49152);
                    assert_eq!(reply_queue(remote, local), owner);
                    let mut response = [0; 1472];
                    for round in 0..ROUNDS + 3 {
                        let length = match round {
                            0 => 0,
                            1 => 1,
                            2 => 7,
                            _ => 1472,
                        };
                        let payload: Vec<_> = (0..length)
                            .map(|offset| {
                                (offset as u8)
                                    .wrapping_add(index as u8)
                                    .wrapping_add(round as u8)
                            })
                            .collect();
                        assert_eq!(socket.send(&payload).await.unwrap(), length);
                        assert_eq!(socket.recv(&mut response).await.unwrap(), length);
                        assert_eq!(&response[..length], payload);
                    }
                    socket.close();
                    local
                });
            }
            while let Some(result) = tasks.join_next().await {
                let port = result.unwrap();
                drop(UdpSocket::bind(&ctx.reactor, port, 1, 1, 64).unwrap());
            }
        }
    });
    finished.store(true, Ordering::Release);
    controller.join().map_err(|_| "UDP fabric panicked")??;
    result?;
    let mut client = Arc::try_unwrap(client).unwrap_or_else(|_| panic!("UDP client escaped"));
    let mut peer = Arc::try_unwrap(peer).unwrap_or_else(|_| panic!("UDP peer escaped"));
    assert!(
        client
            .rx
            .iter()
            .chain(&client.tx)
            .chain(&peer.rx)
            .chain(&peer.tx)
            .all(|ring| ring.is_empty())
    );
    client.close()?;
    peer.close()?;
    drop((client, peer));
    assert_eq!(pool.avail_count(), available);
    Ok(())
}
