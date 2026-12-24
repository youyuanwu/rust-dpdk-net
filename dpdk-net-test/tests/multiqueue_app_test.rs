//! Application behavior under software steering, not hardware RSS configuration.

use dpdk_net::api::rte::eth::{EthDev, RSS_KEY_40};
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::DpdkDevice;
use dpdk_net::socket::TcpListener;
use dpdk_net_sys::ffi;
use dpdk_net_test::eal::init_eal;
use dpdk_net_test::ring::{InterruptMode, Packet, RingPort};
use dpdk_net_test::watchdog::Watchdog;
use dpdk_net_util::{ArpQueue, DpdkApp, PollMode, WorkerContext};
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as NetworkInstant;
use smoltcp::wire::{
    ArpOperation, ArpPacket, ArpRepr, EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress,
    IpCidr, IpProtocol, Ipv4Address, Ipv4Packet, TcpPacket,
};
use std::collections::HashSet;
use std::future::{Future, poll_fn};
use std::num::NonZeroU32;
use std::sync::{Arc, mpsc};
use std::task::Poll;
use std::time::{Duration, Instant};

const SERVER_IP: Ipv4Address = Ipv4Address::new(10, 77, 0, 1);
const PEER_IP: Ipv4Address = Ipv4Address::new(10, 77, 0, 2);
const SERVER_PORT: u16 = 8080;
const ROUNDS: usize = 2;
const MESSAGE_LEN: usize = 32;

#[derive(Clone, Copy, Debug)]
struct Flow {
    port: u16,
    hash: u32,
    queue: u16,
}

impl Flow {
    fn queue(self, queue_count: u16) -> u16 {
        self.queue % queue_count
    }
}

// Independently calculated four-queue fixtures; two-queue RETA folds queue IDs modulo 2.
// The default scenario starts on the highest queue; nonzero ARP producers start with TCP on Q0.
const FLOWS: [Flow; 8] = [
    Flow {
        port: 50009,
        hash: 0x5cfdd0e7,
        queue: 3,
    },
    Flow {
        port: 50011,
        hash: 0x95b2800f,
        queue: 3,
    },
    Flow {
        port: 50000,
        hash: 0xbc30a50c,
        queue: 0,
    },
    Flow {
        port: 50002,
        hash: 0x757ff5e4,
        queue: 0,
    },
    Flow {
        port: 50001,
        hash: 0x2eae04dd,
        queue: 1,
    },
    Flow {
        port: 50003,
        hash: 0xe7e15435,
        queue: 1,
    },
    Flow {
        port: 50008,
        hash: 0xce637136,
        queue: 2,
    },
    Flow {
        port: 50010,
        hash: 0x072c21de,
        queue: 2,
    },
];

#[derive(Clone, Copy)]
enum Frame {
    Arp {
        reply: bool,
    },
    Tcp {
        source: Ipv4Address,
        destination: Ipv4Address,
        source_port: u16,
        destination_port: u16,
    },
}

fn parse_frame(bytes: &[u8]) -> dpdk_net::Result<Frame> {
    let ethernet = EthernetFrame::new_checked(bytes)?;
    match ethernet.ethertype() {
        EthernetProtocol::Arp => {
            let arp = ArpPacket::new_checked(ethernet.payload())?;
            let ArpRepr::EthernetIpv4 { operation, .. } = ArpRepr::parse(&arp)? else {
                return Err("Only Ethernet/IPv4 ARP is supported by this fixture".into());
            };
            match operation {
                ArpOperation::Request => Ok(Frame::Arp { reply: false }),
                ArpOperation::Reply => Ok(Frame::Arp { reply: true }),
                _ => Err("Unsupported ARP operation in fixture".into()),
            }
        }
        EthernetProtocol::Ipv4 => {
            let ipv4 = Ipv4Packet::new_checked(ethernet.payload())?;
            if ipv4.version() != 4 {
                return Err("Invalid IPv4 version in fixture".into());
            }
            if ipv4.more_frags() || ipv4.frag_offset() != 0 {
                return Err("Fragmented IPv4 is outside this fixture's scope".into());
            }
            if ipv4.next_header() != IpProtocol::Tcp {
                return Err("Only IPv4/TCP traffic is supported by this fixture".into());
            }
            let tcp = TcpPacket::new_checked(ipv4.payload())?;
            Ok(Frame::Tcp {
                source: ipv4.src_addr(),
                destination: ipv4.dst_addr(),
                source_port: tcp.src_port(),
                destination_port: tcp.dst_port(),
            })
        }
        _ => Err("Unexpected Ethernet protocol in fixture".into()),
    }
}

struct SoftwareRss {
    key: Vec<u32>,
    reta: Vec<u16>,
}

impl SoftwareRss {
    fn new(reta: Vec<u16>, queues: u16) -> dpdk_net::Result<Self> {
        if queues == 0 || !reta.len().is_power_of_two() {
            return Err("RSS fixture requires queues and a power-of-two RETA".into());
        }
        if reta.iter().any(|queue| *queue >= queues) {
            return Err("RSS fixture RETA references an unavailable queue".into());
        }
        let key = RSS_KEY_40
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_ne_bytes(*bytes))
            .collect();
        Ok(Self { key, reta })
    }

    fn route(&self, bytes: &[u8]) -> dpdk_net::Result<(u16, Option<(u16, u32)>)> {
        match parse_frame(bytes)? {
            Frame::Arp { .. } => Ok((0, None)),
            Frame::Tcp {
                source,
                destination,
                source_port,
                destination_port,
            } => {
                if source != PEER_IP || destination != SERVER_IP || destination_port != SERVER_PORT
                {
                    return Err("Unexpected TCP endpoints entering the server".into());
                }
                let mut tuple = [
                    u32::from_be_bytes(source.octets()),
                    u32::from_be_bytes(destination.octets()),
                    (u32::from(source_port) << 16) | u32::from(destination_port),
                ];
                let hash =
                    unsafe { ffi::rust_softrss(tuple.as_mut_ptr(), 3, self.key.as_ptr().cast()) };
                Ok((
                    self.reta[hash as usize & (self.reta.len() - 1)],
                    Some((source_port, hash)),
                ))
            }
        }
    }
}

#[derive(Debug)]
enum Event {
    Ready { queue: u16, lcore: u32 },
    Echo { queue: u16, port: u16, round: usize },
    Closed { queue: u16 },
}

#[derive(Debug)]
struct Report {
    queues: u16,
    arp_queue: u16,
    lcores: Vec<Option<u32>>,
    echoes: [[bool; ROUNDS]; FLOWS.len()],
    closed: Vec<bool>,
    ingress: [usize; FLOWS.len()],
    egress: [usize; FLOWS.len()],
    arp_replies: usize,
    arp_requests: Vec<usize>,
}

fn flow_index(port: u16) -> dpdk_net::Result<usize> {
    FLOWS
        .iter()
        .position(|flow| flow.port == port)
        .ok_or_else(|| format!("Unknown fixture flow on port {port}").into())
}

impl Report {
    fn new(queues: u16, arp_queue: u16) -> Self {
        Self {
            queues,
            arp_queue,
            lcores: vec![None; usize::from(queues)],
            echoes: [[false; ROUNDS]; FLOWS.len()],
            closed: vec![false; usize::from(queues)],
            ingress: [0; FLOWS.len()],
            egress: [0; FLOWS.len()],
            arp_replies: 0,
            arp_requests: vec![0; usize::from(queues)],
        }
    }

    fn record(&mut self, event: Event) -> dpdk_net::Result<()> {
        match event {
            Event::Ready { queue, lcore } => {
                let entry = self
                    .lcores
                    .get_mut(usize::from(queue))
                    .ok_or("Unexpected worker queue")?;
                if entry.replace(lcore).is_some() {
                    return Err("Worker reported readiness twice".into());
                }
            }
            Event::Echo { queue, port, round } => {
                let index = flow_index(port)?;
                if queue != FLOWS[index].queue(self.queues)
                    || round >= ROUNDS
                    || self.echoes[index][round]
                {
                    return Err(format!(
                        "Incorrect or duplicate echo event for {port}/{round} on queue {queue}"
                    )
                    .into());
                }
                self.echoes[index][round] = true;
            }
            Event::Closed { queue } => {
                let entry = self
                    .closed
                    .get_mut(usize::from(queue))
                    .ok_or("Unexpected closing queue")?;
                if *entry {
                    return Err("Worker reported completion twice".into());
                }
                *entry = true;
            }
        }
        Ok(())
    }

    fn validate(&self) -> dpdk_net::Result<()> {
        if self.lcores.iter().any(Option::is_none)
            || self.lcores.iter().collect::<HashSet<_>>().len() != usize::from(self.queues)
        {
            return Err(format!("Expected {} distinct EAL workers", self.queues).into());
        }
        if self.echoes.iter().flatten().any(|echoed| !echoed)
            || self.ingress.iter().any(|count| *count < ROUNDS + 2)
            || self.egress.contains(&0)
            || self.closed.contains(&false)
        {
            return Err(format!("Incomplete flow/queue coverage: {self:?}").into());
        }
        let first_queue = if self.arp_queue == 0 {
            self.queues - 1
        } else {
            0
        };
        if self.arp_replies != 1
            || self.arp_requests[usize::from(first_queue)] != 1
            || self.arp_requests.iter().sum::<usize>() != 1
        {
            return Err(format!(
                "Expected one ARP discovery from queue {first_queue} via queue {}: {self:?}",
                self.arp_queue
            )
            .into());
        }
        Ok(())
    }
}

fn message(port: u16, round: usize) -> [u8; MESSAGE_LEN] {
    let mut bytes = [u8::try_from(round).expect("Fixture round exceeds u8"); MESSAGE_LEN];
    bytes[..2].copy_from_slice(&port.to_be_bytes());
    bytes
}

async fn bounded<F: Future>(future: F, operation: &str) -> dpdk_net::Result<F::Output> {
    let deadline = Instant::now() + Duration::from_secs(5);
    tokio::pin!(future);
    poll_fn(|cx| {
        if Instant::now() >= deadline {
            return Poll::Ready(Err(format!("Worker timed out during {operation}").into()));
        }
        // Let the worker's network and timer wakes drive pending socket operations.
        future.as_mut().poll(cx).map(Ok)
    })
    .await
}

// With no peer traffic or socket work yet, only RX can wake this parked worker.
// A running blocking task inhibits Tokio's automatic advance to the safety timer.
async fn check_rx_wake(
    server: Arc<RingPort>,
    pool: Arc<MemPool>,
    queue: u16,
) -> dpdk_net::Result<()> {
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let metrics = tokio::runtime::Handle::current().metrics();
    let result = tokio::task::spawn_blocking(move || -> dpdk_net::Result<()> {
        let ring = &server.rx[usize::from(queue)];
        let packet = Packet::new(&pool, &[0; 60])?;
        let deadline = Instant::now() + Duration::from_secs(3);
        // Every lcore runs its own current-thread runtime (worker index zero).
        while metrics.worker_park_unpark_count(0).is_multiple_of(2) {
            if Instant::now() >= deadline {
                return Err(format!("Queue {queue} did not park").into());
            }
            std::thread::yield_now();
        }
        ring.enqueue(packet)
            .map_err(|_| "RX wake probe ring full")?;
        while !ring.is_empty() {
            if Instant::now() >= deadline {
                return Err(format!("RX did not wake parked queue {queue}").into());
            }
            std::thread::yield_now();
        }
        Ok(())
    })
    .await;
    let elapsed = start.elapsed();
    tokio::time::resume();
    result??;
    assert!(
        elapsed.is_zero(),
        "Timer masked a missed RX wake on queue {queue}"
    );
    Ok(())
}

async fn serve_worker(
    ctx: WorkerContext,
    events: &mpsc::Sender<Event>,
    queues: u16,
) -> dpdk_net::Result<()> {
    let queue = ctx.queue_id;
    if queue >= queues {
        return Err("Unexpected application queue".into());
    }
    let mut listener = TcpListener::bind(&ctx.reactor, SERVER_PORT, 4096, 4096)?;
    events.send(Event::Ready {
        queue,
        lcore: ctx.lcore.id(),
    })?;
    for _ in FLOWS.iter().filter(|flow| flow.queue(queues) == queue) {
        let stream = bounded(listener.accept(), "accept").await??;
        for round in 0..ROUNDS {
            let mut request = [0; MESSAGE_LEN];
            let mut received = 0;
            while received < request.len() {
                let count = bounded(stream.recv(&mut request[received..]), "receive").await??;
                if count == 0 {
                    return Err("Peer closed before sending the complete request".into());
                }
                received += count;
            }
            let port = u16::from_be_bytes([request[0], request[1]]);
            let flow = FLOWS[flow_index(port)?];
            if flow.queue(queues) != queue || request != message(port, round) {
                return Err(format!("Incorrect request on queue {queue}, flow {port}").into());
            }
            bounded(stream.send(&request), "echo").await??;
            events.send(Event::Echo { queue, port, round })?;
        }
        bounded(stream.close(), "close").await??;
    }
    drop(listener);
    events.send(Event::Closed { queue })?;
    Ok(())
}

struct Peer {
    device: DpdkDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    server: Arc<RingPort>,
    port: Arc<RingPort>,
    rss: SoftwareRss,
    events: mpsc::Receiver<Event>,
    report: Report,
}

impl Peer {
    fn new(
        server: Arc<RingPort>,
        port: Arc<RingPort>,
        pool: Arc<MemPool>,
        events: mpsc::Receiver<Event>,
        queues: u16,
        arp_queue: u16,
    ) -> dpdk_net::Result<Self> {
        let mut device = DpdkDevice::new(
            RxQueue::new(port.dev.port_id(), 0),
            TxQueue::new(port.dev.port_id(), 0),
            pool,
            1500,
            2048,
        );
        let mut iface = Interface::new(
            Config::new(EthernetAddress([0x02, 0, 0, 0, 0, 2]).into()),
            &mut device,
            NetworkInstant::now(),
        );
        iface.update_ip_addrs(|addresses| {
            addresses
                .push(IpCidr::new(IpAddress::Ipv4(PEER_IP), 24))
                .expect("Peer has room for its single IPv4 address");
        });
        Ok(Self {
            device,
            iface,
            sockets: SocketSet::new(vec![]),
            server,
            port,
            rss: SoftwareRss::new((0..128).map(|index| index % queues).collect(), queues)?,
            events,
            report: Report::new(queues, arp_queue),
        })
    }

    fn pump(&mut self) -> dpdk_net::Result<()> {
        while let Some(packet) = self.port.tx[0].dequeue() {
            let (queue, flow) = self.rss.route(packet.mbuf.data())?;
            if let Some((port, hash)) = flow {
                let index = flow_index(port)?;
                if hash != FLOWS[index].hash || queue != FLOWS[index].queue(self.report.queues) {
                    return Err(
                        format!("Steering disagrees with known fixture for flow {port}").into(),
                    );
                }
                self.report.ingress[index] += 1;
            } else {
                if queue != 0 {
                    return Err("ARP must be delivered only to queue 0".into());
                }
                if let Frame::Arp { reply: true } = parse_frame(packet.mbuf.data())? {
                    self.report.arp_replies += 1;
                }
                if self.report.arp_queue != 0 {
                    // Bypass only the mock PMD's fixed queue-zero ARP steering.
                    self.server.rx[usize::from(self.report.arp_queue)]
                        .enqueue(packet)
                        .map_err(|_| "ARP producer RX ring full")?;
                    continue;
                }
            }
            let actual = self
                .server
                .inject(packet)
                .map_err(|_| format!("Server RX ring {queue} is full"))?;
            assert_eq!(actual, queue, "PMD and reference RSS disagree");
        }
        for (queue, ring) in self.server.tx.iter().enumerate() {
            while let Some(packet) = ring.dequeue() {
                match parse_frame(packet.mbuf.data())? {
                    Frame::Arp { reply: false } => self.report.arp_requests[queue] += 1,
                    Frame::Arp { reply: true } => {}
                    Frame::Tcp {
                        source,
                        destination,
                        source_port,
                        destination_port,
                    } => {
                        let index = flow_index(destination_port)?;
                        if source != SERVER_IP
                            || destination != PEER_IP
                            || source_port != SERVER_PORT
                            || usize::from(FLOWS[index].queue(self.report.queues)) != queue
                        {
                            return Err("Server transmitted a flow from the wrong worker".into());
                        }
                        self.report.egress[index] += 1;
                    }
                }
                self.port.rx[0]
                    .enqueue(packet)
                    .map_err(|_| "Peer RX ring is full")?;
            }
        }
        Ok(())
    }

    fn poll(&mut self, deadline: Instant) -> dpdk_net::Result<()> {
        if Instant::now() >= deadline {
            return Err(format!("Peer timed out: {:?}", self.report).into());
        }
        self.iface
            .poll(NetworkInstant::now(), &mut self.device, &mut self.sockets);
        self.pump()?;
        loop {
            match self.events.try_recv() {
                Ok(event) => self.report.record(event)?,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("Workers disconnected early".into());
                }
            }
        }
        std::thread::yield_now();
        Ok(())
    }

    fn exchange(&mut self, flow: Flow) -> dpdk_net::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 4096]),
            tcp::SocketBuffer::new(vec![0; 4096]),
        );
        socket.connect(
            self.iface.context(),
            (IpAddress::Ipv4(SERVER_IP), SERVER_PORT),
            flow.port,
        )?;
        let handle = self.sockets.add(socket);
        while self.sockets.get::<tcp::Socket>(handle).state() != tcp::State::Established {
            self.poll(deadline)?;
            if self.sockets.get::<tcp::Socket>(handle).state() == tcp::State::Closed {
                return Err(format!("Flow {} closed before establishment", flow.port).into());
            }
        }
        for round in 0..ROUNDS {
            let request = message(flow.port, round);
            let mut sent = 0;
            while sent < request.len() {
                let socket = self.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_send() {
                    sent += socket.send_slice(&request[sent..])?;
                }
                self.poll(deadline)?;
            }
            let mut response = [0; MESSAGE_LEN];
            let mut received = 0;
            while received < response.len() {
                self.poll(deadline)?;
                let socket = self.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_recv() {
                    received += socket.recv_slice(&mut response[received..])?;
                } else if !socket.may_recv() {
                    return Err(format!("Flow {} closed before echo completion", flow.port).into());
                }
            }
            if response != request {
                return Err(format!("Incorrect echo for flow {} round {round}", flow.port).into());
            }
        }
        self.sockets.get_mut::<tcp::Socket>(handle).close();
        while !matches!(
            self.sockets.get::<tcp::Socket>(handle).state(),
            tcp::State::Closed | tcp::State::TimeWait
        ) {
            self.poll(deadline)?;
        }
        self.sockets.remove(handle);
        self.poll(deadline)?;
        Ok(())
    }

    fn run(mut self) -> dpdk_net::Result<Report> {
        while self.report.lcores.iter().any(Option::is_none) {
            let event = self.events.recv_timeout(Duration::from_secs(5))?;
            self.report.record(event)?;
        }
        let mut flows = FLOWS;
        if self.report.arp_queue != 0 {
            flows.swap(0, 2);
        }
        for flow in flows {
            self.exchange(flow)?;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.poll(deadline)?;
            if self.report.closed.iter().all(|closed| *closed)
                && self
                    .server
                    .rx
                    .iter()
                    .chain(&self.server.tx)
                    .all(|ring| ring.is_empty())
                && self
                    .port
                    .rx
                    .iter()
                    .chain(&self.port.tx)
                    .all(|ring| ring.is_empty())
            {
                break;
            }
        }
        self.report.validate()?;
        Ok(self.report)
    }
}

fn fail_native_test(error: impl std::fmt::Display) -> ! {
    eprintln!("Multi-queue application test failed: {error}");
    // Other lcores may still own or access native resources. Do not unwind past them.
    std::process::exit(1);
}

fn queue_count() -> dpdk_net::Result<u16> {
    match std::env::var("DPDK_NET_TEST_QUEUES") {
        Ok(value) if value == "2" => Ok(2),
        Ok(value) if value == "4" => Ok(4),
        Err(std::env::VarError::NotPresent) => Ok(2),
        Ok(value) => Err(format!("DPDK_NET_TEST_QUEUES must be 2 or 4, got {value:?}").into()),
        Err(error) => Err(error.into()),
    }
}

#[test]
fn multiqueue_app_tcp_echo() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(90))?;
    let queues = queue_count()?;
    let name = format!("appmq_{}", std::process::id());
    let _eal = init_eal(&name, queues)?;
    run_tcp_echo(
        &name,
        queues,
        PollMode::Busy,
        InterruptMode::Mask,
        ArpQueue::First,
        0,
    )?;
    if queues == 4 {
        run_tcp_echo(
            &name,
            queues,
            PollMode::Busy,
            InterruptMode::Mask,
            ArpQueue::Index(1),
            1,
        )?;
    }
    // Exercise both producers within the existing waiting-mode matrix. Each
    // extra application run would add a full TCP TIME_WAIT to the watchdog.
    for (interrupts, selection, arp_queue) in [
        (InterruptMode::Mask, ArpQueue::First, 0),
        (InterruptMode::Completion, ArpQueue::Last, queues - 1),
    ] {
        for mode in [
            PollMode::Interrupt,
            PollMode::Adaptive {
                idle_poll_threshold: NonZeroU32::new(3).unwrap(),
            },
        ] {
            run_tcp_echo(&name, queues, mode, interrupts, selection, arp_queue)?;
        }
    }
    Ok(())
}

fn run_tcp_echo(
    name: &str,
    queues: u16,
    mode: PollMode,
    interrupts: InterruptMode,
    selection: ArpQueue,
    arp_queue: u16,
) -> dpdk_net::Result<()> {
    println!(
        "Running TCP/ARP coverage with {queues} queues, ARP {selection:?}, {mode:?}, {interrupts:?} PMD"
    );
    let ports_before = EthDev::count_avail();
    let pool = Arc::new(MemPool::create(
        name,
        &MemPoolConfig::new()
            .num_mbufs(2047)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let server = Arc::new(RingPort::new_with_interrupt_mode(
        name, queues, 256, &pool, None, interrupts,
    )?);
    let mut peer_port = RingPort::new(
        &format!("peer_{}", std::process::id()),
        1,
        256,
        &pool,
        Some(&pool),
    )?;
    peer_port.start(&pool)?;
    let peer_port = Arc::new(peer_port);
    let (finish, finished) = tokio::sync::watch::channel(());
    let (events, receiver) = mpsc::channel();
    let report = std::thread::scope(|scope| -> dpdk_net::Result<Report> {
        let controller = {
            let server = server.clone();
            let port = peer_port.clone();
            let pool = pool.clone();
            std::thread::Builder::new()
                .name("rss-peer".into())
                .spawn_scoped(scope, move || {
                    let result = Peer::new(server, port, pool, receiver, queues, arp_queue)
                        .and_then(Peer::run);
                    let report = result.unwrap_or_else(|error| fail_native_test(error));
                    finish
                        .send(())
                        .unwrap_or_else(|error| fail_native_test(error));
                    report
                })?
        };
        let app = DpdkApp::new()
            .eth_dev(server.dev.port_id())
            .arp_queue(selection)
            .poll_mode(mode)
            .ip(SERVER_IP)
            .gateway(PEER_IP)
            .mbufs_per_queue(1024)
            .descriptors(128, 128);
        let server = server.clone();
        let pool = pool.clone();
        app.run(move |ctx| {
            let server = server.clone();
            let pool = pool.clone();
            let events = events.clone();
            let mut finished = finished.clone();
            async move {
                if mode != PollMode::Busy {
                    check_rx_wake(server.clone(), pool, ctx.queue_id)
                        .await
                        .unwrap_or_else(|error| fail_native_test(error));
                    let queue = ctx.queue_id;
                    let acks = server.rx[usize::from(queue)].rx_completion_ack_count();
                    if acks != usize::from(interrupts == InterruptMode::Completion) {
                        fail_native_test(format!(
                            "{interrupts:?}: queue {queue} acknowledged {acks} completions for one RX wake"
                        ));
                    }
                }
                serve_worker(ctx, &events, queues)
                    .await
                    .unwrap_or_else(|error| fail_native_test(error));
                finished
                    .changed()
                    .await
                    .unwrap_or_else(|error| fail_native_test(error));
            }
        });
        controller
            .join()
            .map_err(|_| "Peer controller panicked".into())
    })?;
    report.validate()?;
    for (queue, ring) in server.rx.iter().enumerate() {
        let count = ring.rx_interrupt_count();
        assert_eq!(
            count > 0,
            mode != PollMode::Busy,
            "{mode:?}: queue {queue} signaled {count} times"
        );
    }
    let mut server =
        Arc::try_unwrap(server).unwrap_or_else(|_| panic!("Server ring handles escaped"));
    let mut peer_port =
        Arc::try_unwrap(peer_port).unwrap_or_else(|_| panic!("Peer ring handles escaped"));
    server.close()?;
    peer_port.close()?;
    drop(server);
    drop(peer_port);
    assert_eq!(pool.avail_count(), available, "Fixture leaked peer mbufs");
    assert_eq!(EthDev::count_avail(), ports_before);
    Ok(())
}

#[test]
fn rss_validates_configuration_and_frames() {
    assert!(SoftwareRss::new(vec![], 2).is_err());
    assert!(SoftwareRss::new(vec![0, 1, 0], 2).is_err());
    assert!(SoftwareRss::new(vec![0, 2], 2).is_err());
    assert!(SoftwareRss::new(vec![0, 1], 0).is_err());
    let rss = SoftwareRss::new(vec![0, 1], 2).unwrap();
    assert!(rss.route(&[0; 13]).is_err());
    assert!(rss.route(&[0; 64]).is_err());

    let mut bytes = [0; 54];
    {
        let mut ethernet = EthernetFrame::new_unchecked(&mut bytes[..]);
        ethernet.set_ethertype(EthernetProtocol::Ipv4);
        let mut ipv4 = Ipv4Packet::new_unchecked(ethernet.payload_mut());
        ipv4.set_version(4);
        ipv4.set_header_len(20);
        ipv4.set_total_len(40);
        ipv4.set_next_header(IpProtocol::Tcp);
        ipv4.set_src_addr(PEER_IP);
        ipv4.set_dst_addr(SERVER_IP);
        let mut tcp = TcpPacket::new_unchecked(ipv4.payload_mut());
        tcp.set_header_len(20);
        tcp.set_src_port(FLOWS[0].port);
        tcp.set_dst_port(SERVER_PORT);
    }
    for queues in [2, 4] {
        let rss = SoftwareRss::new((0..128).map(|index| index % queues).collect(), queues).unwrap();
        for flow in FLOWS {
            {
                let mut ethernet = EthernetFrame::new_unchecked(&mut bytes[..]);
                let mut ipv4 = Ipv4Packet::new_unchecked(ethernet.payload_mut());
                let mut tcp = TcpPacket::new_unchecked(ipv4.payload_mut());
                tcp.set_src_port(flow.port);
            }
            assert_eq!(
                rss.route(&bytes).unwrap(),
                (flow.queue(queues), Some((flow.port, flow.hash)))
            );
        }
    }
    for (more, offset) in [(true, 0), (false, 8)] {
        {
            let mut ethernet = EthernetFrame::new_unchecked(&mut bytes[..]);
            let mut ipv4 = Ipv4Packet::new_unchecked(ethernet.payload_mut());
            ipv4.set_more_frags(more);
            ipv4.set_frag_offset(offset);
        }
        assert!(rss.route(&bytes).is_err());
    }
    {
        let mut ethernet = EthernetFrame::new_unchecked(&mut bytes[..]);
        let mut ipv4 = Ipv4Packet::new_unchecked(ethernet.payload_mut());
        ipv4.set_frag_offset(0);
        ipv4.set_version(6);
    }
    assert!(rss.route(&bytes).is_err());
}
