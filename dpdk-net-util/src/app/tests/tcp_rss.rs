use super::*;
use crate::bridge::DpdkBridge;
use dpdk_net::socket::{ConnectError, ListenError, TcpStream, UdpSocket};
use std::collections::BTreeSet;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::compat::FuturesAsyncReadCompatExt;

const LATE_PEER: Ipv4Address = Ipv4Address::new(10, 77, 0, 3);
const RETA: [u16; 8] = [1, 0, 1, 1, 0, 0, 1, 0];

fn reply_queue(remote: Ipv4Address, port: u16) -> u16 {
    reference_reply_queue(&RSS_KEY_40, &RETA, remote, 8080, SERVER, port)
}

pub(super) fn reference_reply_queue(
    key: &[u8],
    reta: &[u16],
    remote: Ipv4Address,
    remote_port: u16,
    local: Ipv4Address,
    port: u16,
) -> u16 {
    let mut tuple = Vec::from(remote.octets());
    tuple.extend_from_slice(&local.octets());
    tuple.extend_from_slice(&remote_port.to_be_bytes());
    tuple.extend_from_slice(&port.to_be_bytes());
    let mut hash = 0u32;
    // Independent bit-by-bit oracle, not the production DPDK hash helper.
    for bit in 0..96 {
        if tuple[bit / 8] & (0x80 >> (bit % 8)) != 0 {
            let mut window = 0u32;
            for offset in 0..32 {
                let key_bit = bit + offset;
                window = (window << 1) | u32::from((key[key_bit / 8] >> (7 - key_bit % 8)) & 1);
            }
            hash ^= window;
        }
    }
    reta[hash as usize & (reta.len() - 1)]
}

fn prepared(port: &RingPort, pool: Arc<MemPool>) -> dpdk_net::Result<PreparedWorkers> {
    Ok(PreparedWorkers {
        port_id: port.dev.port_id(),
        pool,
        mac: EthernetAddress(port.dev.mac_addr()?.addr_bytes),
        ip: SERVER,
        gateway: PEER,
        lcores: Lcore::all().collect(),
        interrupts: None,
        fragments: None,
        tcp_rss: Some(TcpRssPolicy::for_software_test(
            port.dev.port_id(),
            SERVER,
            &RSS_KEY_40,
            RETA.to_vec(),
            2,
        )?),
        udp_rss: None,
    })
}

async fn exchange(
    stream: TcpStream,
    owner: u16,
    client: u8,
    chunks: usize,
) -> dpdk_net::Result<()> {
    stream
        .wait_connected()
        .await
        .map_err(|_| "TCP handshake failed")?;
    for chunk in 0..chunks {
        let payload: Vec<_> = (0..4096)
            .map(|offset| {
                (offset as u8)
                    .wrapping_add(client)
                    .wrapping_add(chunk as u8)
                    .wrapping_add(owner as u8)
            })
            .collect();
        let mut sent = 0;
        while sent < payload.len() {
            let count = stream.send(&payload[sent..]).await?;
            assert_ne!(count, 0);
            sent += count;
        }
        let mut response = vec![0; payload.len()];
        let mut received = 0;
        while received < response.len() {
            let count = stream.recv(&mut response[received..]).await?;
            assert_ne!(count, 0, "Echo closed before the complete response");
            received += count;
        }
        assert_eq!(response, payload);
    }
    stream.close().await?;
    Ok(())
}

struct Fabric {
    client: Arc<RingPort>,
    peer: Arc<RingPort>,
    pool: Arc<MemPool>,
    cancel: [u16; 2],
    seen_cancel: Arc<[AtomicBool; 2]>,
    established: [BTreeSet<u16>; 2],
    late_arp: bool,
    zero_finished: Arc<AtomicBool>,
}

impl Fabric {
    fn pump(&mut self) -> dpdk_net::Result<()> {
        for (queue, ring) in self.client.tx.iter().enumerate() {
            while let Some(packet) = ring.dequeue() {
                let ethernet = EthernetFrame::new_checked(packet.mbuf.data())?;
                if ethernet.ethertype() == EthernetProtocol::Ipv4 {
                    let ip = Ipv4Packet::new_checked(ethernet.payload())?;
                    let tcp = TcpPacket::new_checked(ip.payload())?;
                    assert_eq!(ip.src_addr(), SERVER);
                    assert_eq!(reply_queue(ip.dst_addr(), tcp.src_port()), queue as u16);
                    if tcp.src_port() == self.cancel[queue] {
                        if tcp.syn() {
                            self.seen_cancel[queue].store(true, Ordering::Release);
                        }
                        continue;
                    }
                    if tcp.syn() {
                        self.established[queue].insert(tcp.src_port());
                    }
                } else {
                    let arp = smoltcp::wire::ArpPacket::new_checked(ethernet.payload())?;
                    if arp.target_protocol_addr() == LATE_PEER.octets()
                        && self.zero_finished.load(Ordering::Acquire)
                    {
                        self.late_arp = true;
                    }
                }
                self.peer.rx[0]
                    .enqueue(packet)
                    .map_err(|_| "Peer RX full")?;
            }
        }
        while let Some(packet) = self.peer.tx[0].dequeue() {
            let ethernet = EthernetFrame::new_checked(packet.mbuf.data())?;
            let queue = if ethernet.ethertype() == EthernetProtocol::Arp {
                0
            } else {
                let ip = Ipv4Packet::new_checked(ethernet.payload())?;
                let tcp = TcpPacket::new_checked(ip.payload())?;
                assert_eq!(ip.dst_addr(), SERVER);
                reply_queue(ip.src_addr(), tcp.dst_port()) as usize
            };
            self.client.rx[queue]
                .enqueue(packet)
                .map_err(|_| "Client RX full")?;
        }
        Ok(())
    }

    fn run(mut self, finished: Arc<AtomicBool>) -> dpdk_net::Result<()> {
        let mut device = DpdkDevice::new(
            RxQueue::new(self.peer.dev.port_id(), 0),
            TxQueue::new(self.peer.dev.port_id(), 0),
            self.pool.clone(),
            1500,
            2048,
        );
        let mut iface = Interface::new(
            Config::new(EthernetAddress([2, 0, 0, 0, 0, 2]).into()),
            &mut device,
            Instant::from(std::time::Instant::now()),
        );
        iface.update_ip_addrs(|addresses| {
            for address in [PEER, LATE_PEER] {
                addresses.push(IpCidr::new(address.into(), 24)).unwrap();
            }
        });
        let mut sockets = SocketSet::new(vec![]);
        for _ in 0..12 {
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 4096]),
                tcp::SocketBuffer::new(vec![0; 4096]),
            );
            socket.set_ack_delay(None);
            socket.listen(8080)?;
            sockets.add(socket);
        }
        let deadline = WallInstant::now() + Duration::from_secs(30);
        let mut bytes = 0;
        while !finished.load(Ordering::Acquire) {
            if WallInstant::now() >= deadline {
                return Err("RSS active-open fabric deadline exceeded".into());
            }
            self.pump()?;
            iface.poll(
                Instant::from(std::time::Instant::now()),
                &mut device,
                &mut sockets,
            );
            for (_, socket) in sockets.iter_mut() {
                let smoltcp::socket::Socket::Tcp(socket) = socket else {
                    continue;
                };
                if socket.can_recv() && socket.send_queue() == 0 {
                    let mut buffer = [0; 4096];
                    let length = socket.recv_slice(&mut buffer)?;
                    assert_eq!(socket.send_slice(&buffer[..length])?, length);
                    bytes += length;
                }
                if socket.state() == tcp::State::CloseWait
                    && socket.recv_queue() == 0
                    && socket.send_queue() == 0
                {
                    socket.close();
                }
            }
            self.pump()?;
            std::thread::yield_now();
        }
        for _ in 0..8 {
            iface.poll(
                Instant::from(std::time::Instant::now()),
                &mut device,
                &mut sockets,
            );
            self.pump()?;
        }
        assert_eq!(self.established[0].len(), 5);
        assert_eq!(self.established[1].len(), 6);
        assert!(self.established[0].is_disjoint(&self.established[1]));
        assert_eq!(bytes, 8 * 1024 * 1024 + 3 * 4096);
        assert!(
            self.late_arp,
            "Queue zero stopped before the late neighbor lookup"
        );
        assert!(
            self.seen_cancel
                .iter()
                .all(|flag| flag.load(Ordering::Acquire))
        );
        Ok(())
    }
}

pub(super) fn rss_clients_follow_reverse_tuple_and_keep_queue_zero_alive() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(40))?;
    let name = format!("rss_app_{}", std::process::id());
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(8191)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let mut client = RingPort::new(&name, 2, 512, &pool, Some(&pool))?;
    client.start(&pool)?;
    let prepared = prepared(&client, pool.clone())?;
    let mut peer = RingPort::new(
        &format!("rss_peer_{}", std::process::id()),
        1,
        512,
        &pool,
        Some(&pool),
    )?;
    peer.start(&pool)?;
    let client = Arc::new(client);
    let peer = Arc::new(peer);
    let zero_finished = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let seen_cancel = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
    let (bridge, bridge_workers) = DpdkBridge::pair();
    let bridge_workers = Arc::new(bridge_workers);
    let registered = Arc::new(AtomicUsize::new(0));
    let cancel = [0u16, 1].map(|queue| {
        (60000..61000)
            .find(|port| reply_queue(PEER, *port) == queue)
            .unwrap()
    });
    let fabric = Fabric {
        client: client.clone(),
        peer: peer.clone(),
        pool: pool.clone(),
        cancel,
        seen_cancel: seen_cancel.clone(),
        established: Default::default(),
        late_arp: false,
        zero_finished: zero_finished.clone(),
    };
    let controller = {
        let finished = finished.clone();
        std::thread::spawn(move || fabric.run(finished))
    };
    let result = DpdkApp::run_prepared(prepared, move |ctx| {
        let zero_finished = zero_finished.clone();
        let seen_cancel = seen_cancel.clone();
        let bridge = bridge.clone();
        let bridge_workers = bridge_workers.clone();
        let registered = registered.clone();
        async move {
            let queue = ctx.queue_id;
            assert_eq!(
                UdpSocket::connect(
                    &ctx.reactor,
                    smoltcp::wire::IpEndpoint::new(PEER.into(), 9000),
                    usize::MAX,
                    usize::MAX,
                    usize::MAX,
                )
                .err()
                .unwrap()
                .kind(),
                std::io::ErrorKind::Unsupported,
                "TCP RSS must not enable UDP clients",
            );
            bridge_workers.spawn(&ctx.reactor);
            registered.fetch_add(1, Ordering::AcqRel);
            let _listener = TcpListener::bind(&ctx.reactor, 55000, 4096, 4096).unwrap();
            assert!(matches!(
                TcpStream::connect(
                    &ctx.reactor,
                    PEER.into(),
                    8080,
                    55000,
                    usize::MAX,
                    usize::MAX
                ),
                Err(ConnectError::AddrInUse)
            ));
            let wrong = (62000..63000)
                .find(|port| reply_queue(PEER, *port) != queue)
                .unwrap();
            assert!(matches!(
                TcpStream::connect(
                    &ctx.reactor,
                    PEER.into(),
                    8080,
                    wrong,
                    usize::MAX,
                    usize::MAX
                ),
                Err(ConnectError::WrongQueue)
            ));
            drop(TcpStream::connect(&ctx.reactor, PEER.into(), 8080, 0, 4096, 4096).unwrap());
            let cancelled = TcpStream::connect(
                &ctx.reactor,
                PEER.into(),
                8080,
                cancel[queue as usize],
                4096,
                4096,
            )
            .unwrap();
            while !seen_cancel[queue as usize].load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
            drop(cancelled);
            let mut tasks = tokio::task::JoinSet::new();
            for index in 0..4 {
                let stream =
                    TcpStream::connect(&ctx.reactor, PEER.into(), 8080, 0, 4096, 4096).unwrap();
                tasks.spawn_local(exchange(stream, queue, index, 256));
            }
            while let Some(result) = tasks.join_next().await {
                result.unwrap().unwrap();
            }
            if queue == 0 {
                zero_finished.store(true, Ordering::Release);
            } else {
                while registered.load(Ordering::Acquire) != 2 {
                    tokio::task::yield_now().await;
                }
                while !zero_finished.load(Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
                bridge.wait_ready().await;
                for _ in 0..2 {
                    let mut stream = bridge.connect(PEER.into(), 8080).await.unwrap().compat();
                    let request = [0x5a; 4096];
                    stream.write_all(&request).await.unwrap();
                    let mut response = [0; 4096];
                    stream.read_exact(&mut response).await.unwrap();
                    assert_eq!(response, request);
                    stream.shutdown().await.unwrap();
                }
                let late = TcpStream::connect(&ctx.reactor, LATE_PEER.into(), 8080, 0, 4096, 4096)
                    .unwrap();
                exchange(late, queue, 4, 1).await.unwrap();
            }
        }
    });
    finished.store(true, Ordering::Release);
    controller.join().map_err(|_| "RSS fabric panicked")??;
    result?;
    let mut client = Arc::try_unwrap(client).unwrap_or_else(|_| panic!("Client handles escaped"));
    let mut peer = Arc::try_unwrap(peer).unwrap_or_else(|_| panic!("Peer handles escaped"));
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

struct TaskDrop(Arc<[AtomicBool; 2]>, usize);

impl Drop for TaskDrop {
    fn drop(&mut self) {
        self.0[self.1].store(true, Ordering::Release);
    }
}

pub(super) fn group_shutdown_cancels_tasks_and_reports_escaped_sockets() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(20))?;
    thread_local! {
        static ESCAPED: std::cell::RefCell<Option<(ReactorHandle, TcpStream, TcpListener, UdpSocket)>> = const { std::cell::RefCell::new(None) };
    }
    let name = format!("app_scope_{}", std::process::id());
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(1023)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let mut port = RingPort::new(&name, 2, 128, &pool, Some(&pool))?;
    port.start(&pool)?;
    let workers = prepared(&port, pool.clone())?;
    let arp = dpdk_net_test::util::build_arp_reply(
        workers.mac.0,
        SERVER.octets(),
        [2, 0, 0, 0, 0, 2],
        PEER.octets(),
    );
    port.rx[0]
        .enqueue(Packet::new(&pool, &arp)?)
        .map_err(|_| "Scope test RX full")?;
    let dropped = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
    let reports = dropped.clone();
    let zero_finished = Arc::new(AtomicBool::new(false));
    let probe_requested = Arc::new(AtomicBool::new(false));
    let probe_finished = Arc::new(AtomicBool::new(false));
    let result = DpdkApp::run_prepared(workers, move |ctx| {
        let dropped = dropped.clone();
        let zero_finished = zero_finished.clone();
        let probe_requested = probe_requested.clone();
        let probe_finished = probe_finished.clone();
        async move {
            let queue = ctx.queue_id as usize;
            let listener = TcpListener::bind(&ctx.reactor, 57000, 64, 64).unwrap();
            let udp = UdpSocket::bind(&ctx.reactor, 57001, 1, 1, 64).unwrap();
            let guard = TaskDrop(dropped.clone(), queue);
            let reactor = ctx.reactor.clone();
            let request = probe_requested.clone();
            let response = probe_finished.clone();
            tokio::task::spawn_local(async move {
                let _guard = guard;
                let _sockets = (listener, udp);
                if queue == 0 {
                    while !request.load(Ordering::Acquire) {
                        tokio::task::yield_now().await;
                    }
                    assert!(!reactor.is_shutdown());
                    let _udp = UdpSocket::bind(&reactor, 57004, 1, 1, 64).unwrap();
                    response.store(true, Ordering::Release);
                    std::future::pending::<()>().await;
                }
                std::future::pending::<()>().await;
            });
            if queue == 0 {
                let tcp = TcpStream::connect(&ctx.reactor, PEER.into(), 8080, 0, 64, 64).unwrap();
                let listener = TcpListener::bind(&ctx.reactor, 57002, 64, 64).unwrap();
                let udp = UdpSocket::bind(&ctx.reactor, 57003, 1, 1, 64).unwrap();
                ESCAPED.with(|saved| {
                    *saved.borrow_mut() = Some((ctx.reactor.clone(), tcp, listener, udp))
                });
                zero_finished.store(true, Ordering::Release);
            } else {
                while !zero_finished.load(Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
                probe_requested.store(true, Ordering::Release);
                while !probe_finished.load(Ordering::Acquire) {
                    assert!(
                        !dropped[0].load(Ordering::Acquire),
                        "Early callback completion cancelled its local task"
                    );
                    tokio::task::yield_now().await;
                }
                assert!(!dropped[0].load(Ordering::Acquire));
                assert!(!dropped[1].load(Ordering::Acquire));
            }
        }
    });
    let saved = ESCAPED.with(|saved| saved.borrow_mut().take()).unwrap();
    let (handle, tcp, mut listener, udp) = saved;
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("retained 4 sockets after local task cancellation"),
        "Unexpected shutdown error: {error}"
    );
    assert!(reports.iter().all(|flag| flag.load(Ordering::Acquire)));
    assert!(handle.is_shutdown());
    assert!(!handle.cleanup_pending());
    assert_eq!(handle.socket_count(), 4);
    assert_eq!(tcp.state(), tcp::State::Closed);
    assert!(!udp.is_open());
    assert_eq!(udp.endpoint().port, 0);
    assert!(matches!(
        TcpStream::connect(&handle, PEER.into(), 8080, 0, usize::MAX, usize::MAX),
        Err(ConnectError::InvalidState)
    ));
    assert!(matches!(
        TcpListener::bind(&handle, 57004, usize::MAX, usize::MAX),
        Err(ListenError::InvalidState)
    ));
    assert!(UdpSocket::bind(&handle, 57004, usize::MAX, usize::MAX, usize::MAX).is_err());
    Builder::new_current_thread().build()?.block_on(async {
        assert_eq!(
            tcp.send(b"closed").await.unwrap_err().kind(),
            std::io::ErrorKind::NotConnected
        );
        tcp.close().await.unwrap();
        assert!(listener.accept().await.is_err());
        let mut bytes = [0; 8];
        assert!(udp.recv_from(&mut bytes).await.is_err());
    });
    drop((tcp, listener, udp));
    assert_eq!(handle.socket_count(), 0);
    assert!(!handle.cleanup_pending());
    drop(handle);
    for ring in port.rx.iter().chain(&port.tx) {
        while ring.dequeue().is_some() {}
    }
    port.close()?;
    drop(port);
    assert_eq!(pool.avail_count(), available);
    Ok(())
}

pub(super) fn busy_worker_launch_does_not_join_unrelated_work() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(10))?;
    struct BusyWorker {
        lcore: Lcore,
        release: Arc<AtomicBool>,
    }
    impl Drop for BusyWorker {
        fn drop(&mut self) {
            self.release.store(true, Ordering::Release);
            self.lcore.wait();
        }
    }
    let name = format!("rss_busy_{}", std::process::id());
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(1023)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let mut port = RingPort::new(&name, 2, 128, &pool, Some(&pool))?;
    port.start(&pool)?;
    let workers = prepared(&port, pool.clone())?;
    let lcore = Lcore::workers().next().expect("Missing worker lcore");
    let release = Arc::new(AtomicBool::new(false));
    let released = release.clone();
    lcore.launch(move || {
        while !released.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        0
    })?;
    let busy = BusyWorker { lcore, release };
    let called = Arc::new(AtomicBool::new(false));
    let report = called.clone();
    let result = DpdkApp::run_prepared(workers, move |_| {
        report.store(true, Ordering::Release);
        async {}
    });
    let returned_while_busy = lcore.state() == dpdk_net::api::rte::lcore::State::Running;
    drop(busy);
    assert!(returned_while_busy, "Startup waited for unrelated work");
    assert!(!called.load(Ordering::Acquire));
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains(&format!(
            "Failed to launch on lcore {}: error -16",
            lcore.id()
        )),
        "Unexpected startup error: {error}"
    );
    port.close()?;
    drop(port);
    assert_eq!(pool.avail_count(), available);
    Ok(())
}

pub(super) fn unsupported_startup_and_worker_panic_fail_closed() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(20))?;
    let name = format!("rss_fail_{}", std::process::id());
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(1023)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let mut port = RingPort::new(&name, 2, 128, &pool, Some(&pool))?;
    port.start(&pool)?;
    assert!(TcpRssPolicy::query(port.dev.port_id(), SERVER, 2).is_err());
    let called = Arc::new(AtomicBool::new(false));
    let report = called.clone();
    let rejection = std::panic::catch_unwind(|| {
        DpdkApp::new()
            .eth_dev(port.dev.port_id())
            .ip(SERVER)
            .gateway(PEER)
            .mbufs_per_queue(64)
            .tcp_active_open_rss()
            .run(move |_| {
                report.store(true, Ordering::Release);
                async {}
            });
    })
    .unwrap_err();
    let message = rejection
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| rejection.downcast_ref::<String>().map(String::as_str))
        .unwrap();
    assert!(message.contains("qualified RSS-capable device"));
    assert!(!called.load(Ordering::Acquire));
    let ready = Arc::new(AtomicBool::new(false));
    let result = DpdkApp::run_prepared(prepared(&port, pool.clone())?, move |ctx| {
        let ready = ready.clone();
        async move {
            if ctx.queue_id == 0 {
                while !ready.load(Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
                panic!("Injected worker failure");
            } else {
                ready.store(true, Ordering::Release);
                std::future::pending::<()>().await;
            }
        }
    });
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Injected worker failure")
    );
    let ready = Arc::new(AtomicBool::new(false));
    let task_dropped = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
    let report = task_dropped.clone();
    let result = DpdkApp::run_prepared(prepared(&port, pool.clone())?, move |ctx| {
        let ready = ready.clone();
        let task_dropped = task_dropped.clone();
        async move {
            if ctx.queue_id == 0 {
                let guard = TaskDrop(task_dropped, 0);
                tokio::task::spawn_local(async move {
                    let _guard = guard;
                    ready.store(true, Ordering::Release);
                    std::future::pending::<()>().await;
                });
            } else {
                while !ready.load(Ordering::Acquire) {
                    tokio::task::yield_now().await;
                }
                panic!("Injected failure after callback completion");
            }
        }
    });
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Injected failure after callback completion")
    );
    assert!(report[0].load(Ordering::Acquire));
    assert!(
        Lcore::workers().all(|worker| worker.state() == dpdk_net::api::rte::lcore::State::Wait)
    );
    port.close()?;
    drop(port);
    assert_eq!(pool.avail_count(), available);
    Ok(())
}
