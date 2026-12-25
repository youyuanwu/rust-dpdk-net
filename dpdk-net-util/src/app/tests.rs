use super::network::{FragmentSetup, NetworkSetup};
use super::runner::run_workers;
use super::*;
use dpdk_net::api::rte::eth::{EthDev, RSS_KEY_40};
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::{
    ArpFanout, DpdkDevice, Ipv4FragmentConfig, Ipv4FragmentDispatch, Ipv4Reassembler,
    Ipv4ReassemblyConfig, Ipv4TcpRss,
};
use dpdk_net::runtime::{Reactor, ReactorHandle, RxRegistration, TcpRssPolicy};
use dpdk_net::socket::TcpListener;
use dpdk_net_test::eal::init_eal;
use dpdk_net_test::ring::{Packet, RingPort};
use dpdk_net_test::watchdog::Watchdog;
use smoltcp::iface::{Config, Interface, SocketSet};
use smoltcp::phy::{Device, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpAddress, IpCidr, IpProtocol, Ipv4Packet,
    TcpPacket,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant as WallInstant};
use tokio::runtime::Builder;

mod lifecycle;
mod tcp_rss;
mod udp_rss;

const SERVER: Ipv4Address = Ipv4Address::new(10, 77, 0, 1);
const PEER: Ipv4Address = Ipv4Address::new(10, 77, 0, 2);
// Independently checked ordinary RSS hashes: bc30a50c, 5cfdd0e7, 95b2800f.
const FLOWS: [(u16, u16); 3] = [(50000, 0), (50009, 1), (50011, 1)];

#[test]
fn arp_queue_uses_configured_rx_count() -> dpdk_net::Result<()> {
    assert_eq!(ArpQueue::Last.resolve(1)?, 0);
    assert_eq!(ArpQueue::Index(1).resolve(4)?, 1);
    assert!(ArpQueue::Index(4).resolve(4).is_err());
    assert!(ArpQueue::Index(1).resolve(1).is_err());
    Ok(())
}

fn fail(error: impl std::fmt::Display) -> ! {
    eprintln!("Fragmented application TCP test failed: {error}");
    std::process::exit(1);
}

// Stop the peer when workers finish, and cancel the group if the peer exits
// first, including while workers are waiting on a socket or drain barrier.
fn with_peer<F, Fut>(
    app: DpdkApp,
    peer: impl FnOnce(Arc<AtomicBool>) -> dpdk_net::Result<()> + Send,
    worker: F,
) -> dpdk_net::Result<()>
where
    F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + 'static,
{
    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let runner = AppRunner::new(app)?;
    let shared = runner.shared.clone();
    let finished = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let stop = Stop(finished.clone());
        let controller = scope.spawn(|| -> dpdk_net::Result<()> {
            let _cancel = worker::CancelOnEarlyExit(&shared);
            peer(finished.clone())?;
            if !finished.load(Ordering::Acquire) {
                return Err("RSS peer stopped before the application finished".into());
            }
            Ok(())
        });
        let result = runner.run(worker);
        drop(stop);
        let peer_result = controller
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        peer_result.and(result)
    })
}

fn fragment_config() -> Ipv4FragmentConfig {
    Ipv4FragmentConfig {
        reassembly: Ipv4ReassemblyConfig {
            max_datagrams: 16,
            max_fragments: Ipv4Reassembler::MAX_FRAGMENTS,
            max_packet_len: 65535,
            max_retained_bytes: 1024 * 1024,
            reserve_mbufs: 16,
            timeout_ms: 100,
        },
        inbox_capacity: 8,
        max_completed_bytes: 8192,
    }
}

fn interrupt_fd_counts() -> std::io::Result<(usize, usize)> {
    let mut counts = (0, 0);
    for entry in std::fs::read_dir("/proc/self/fd")? {
        let target = std::fs::read_link(entry?.path())?;
        match target.to_str() {
            Some("anon_inode:[eventfd]") => counts.0 += 1,
            Some("anon_inode:[eventpoll]") => counts.1 += 1,
            _ => {}
        }
    }
    Ok(counts)
}

fn prepare_software_model(
    port: &RingPort,
    pool: Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<NetworkSetup> {
    fragment_config().reassembly.validate()?;
    Ok(NetworkSetup {
        port_id: port.dev.port_id(),
        pool,
        mac: EthernetAddress(port.dev.mac_addr()?.addr_bytes),
        ip: SERVER,
        gateway: PEER,
        lcores: Lcore::all().collect(),
        arp_queue: 0,
        enable_time: false,
        interrupts: None,
        fragments: Some(FragmentSetup {
            rss,
            config: fragment_config(),
            provenance: "net_mock RSS readback (not hardware qualification)",
        }),
        tcp_rss: None,
        udp_rss: None,
    })
}

fn message(port: u16, round: u8) -> [u8; 32] {
    let mut bytes = [round; 32];
    bytes[..2].copy_from_slice(&port.to_be_bytes());
    bytes
}

fn split_ipv4(bytes: &[u8], chunk: usize, id: u16) -> Vec<Vec<u8>> {
    let ip = Ipv4Packet::new_checked(&bytes[14..]).unwrap();
    let payload = ip.payload();
    let mut fragments = Vec::new();
    for start in (0..payload.len()).step_by(chunk) {
        let end = (start + chunk).min(payload.len());
        let mut bytes = bytes[..34].to_vec();
        bytes.extend_from_slice(&payload[start..end]);
        let mut fragment = Ipv4Packet::new_unchecked(&mut bytes[14..]);
        fragment.set_total_len((20 + end - start) as u16);
        fragment.set_ident(id);
        fragment.set_dont_frag(false);
        fragment.set_more_frags(end != payload.len());
        fragment.set_frag_offset(start as u16);
        fragment.fill_checksum();
        fragments.push(bytes);
    }
    fragments
}

fn tcp_frame(port: u16, mac: EthernetAddress) -> Vec<u8> {
    let mut bytes = vec![0; 86];
    let mut ethernet = EthernetFrame::new_unchecked(&mut bytes);
    ethernet.set_src_addr(EthernetAddress([2, 0, 0, 0, 0, 2]));
    ethernet.set_dst_addr(mac);
    ethernet.set_ethertype(EthernetProtocol::Ipv4);
    let mut ip = Ipv4Packet::new_unchecked(ethernet.payload_mut());
    ip.set_version(4);
    ip.set_header_len(20);
    ip.set_total_len(72);
    ip.set_next_header(IpProtocol::Tcp);
    ip.set_src_addr(PEER);
    ip.set_dst_addr(SERVER);
    ip.set_hop_limit(64);
    let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
    tcp.set_src_port(port);
    tcp.set_dst_port(8080);
    tcp.set_header_len(20);
    tcp.payload_mut().copy_from_slice(&message(port, 0));
    tcp.fill_checksum(&PEER.into(), &SERVER.into());
    ip.fill_checksum();
    bytes
}

fn receive(device: &mut DpdkDevice, millis: i64) -> Option<Vec<u8>> {
    device
        .receive(Instant::from_millis(millis))
        .map(|(rx, _)| rx.consume(|bytes| bytes.to_vec()))
}

fn device_ingress_contracts(
    port: &RingPort,
    pool: &Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<()> {
    let available = pool.avail_count();
    let mac = EthernetAddress(port.dev.mac_addr()?.addr_bytes);
    let mut endpoints = Ipv4FragmentDispatch::new(rss, fragment_config())?;
    let receiver = endpoints.pop().unwrap();
    let sender = endpoints.pop().unwrap();
    let mut arp = ArpFanout::new(&[0, 1])?;
    let receiver_arp = arp.pop().unwrap();
    let sender_arp = arp.pop().unwrap();
    let device = |queue| {
        DpdkDevice::new(
            RxQueue::new(port.dev.port_id(), queue),
            TxQueue::new(port.dev.port_id(), queue),
            pool.clone(),
            1500,
            2048,
        )
    };
    let mut zero = device(0)
        .with_arp_fanout(sender_arp)?
        .with_ipv4_fragment_dispatch(sender, mac, SERVER)?;
    let mut one = device(1)
        .with_arp_fanout(receiver_arp)?
        .with_ipv4_fragment_dispatch(receiver, mac, SERVER)?;
    let data = tcp_frame(50009, mac);
    let fragments = split_ipv4(&data, 24, 1000);
    let enqueue = |queue: usize, bytes: &[u8]| {
        port.rx[queue]
            .enqueue(Packet::new(pool, bytes).unwrap())
            .unwrap_or_else(|_| panic!("Preflight RX ring full"));
    };
    enqueue(1, &fragments[0]);
    assert!(receive(&mut one, 0).is_none());
    assert_eq!(one.ipv4_fragment_stats().unwrap().placement_errors, 1);
    enqueue(0, &fragments[0]);
    assert!(receive(&mut zero, 0).is_none());
    assert!(receive(&mut zero, 101).is_none());
    assert_eq!(zero.ipv4_reassembly_stats().unwrap().expired, 1);
    assert_eq!(pool.avail_count(), available);

    for fragment in split_ipv4(&data, 24, 1001).iter().rev() {
        enqueue(0, fragment);
    }
    for _ in 0..6 {
        assert!(receive(&mut zero, 102).is_none());
    }
    let arp = dpdk_net_test::util::build_arp_reply(
        mac.0,
        SERVER.octets(),
        [2, 0, 0, 0, 0, 2],
        PEER.octets(),
    );
    enqueue(0, &arp);
    assert_eq!(receive(&mut zero, 102).unwrap(), arp);
    let ordinary = tcp_frame(50000, mac);
    enqueue(1, &ordinary);
    let delivered: Vec<_> = (0..3).map(|_| receive(&mut one, 102).unwrap()).collect();
    assert!(delivered.contains(&arp));
    assert!(delivered.contains(&ordinary));
    let normalized = delivered
        .iter()
        .find(|bytes| {
            EthernetFrame::new_checked(bytes.as_slice())
                .unwrap()
                .ethertype()
                == EthernetProtocol::Ipv4
                && TcpPacket::new_checked(&bytes[34..]).unwrap().src_port() == 50009
        })
        .unwrap();
    assert!(
        Ipv4Packet::new_checked(&normalized[14..])
            .unwrap()
            .verify_checksum()
    );
    assert_eq!(one.ipv4_fragment_stats().unwrap().received, 1);
    assert_eq!(one.arp_stats().unwrap().received, 1);

    for fragment in split_ipv4(&ordinary, 24, 1002).iter().rev() {
        enqueue(0, fragment);
    }
    let local: Vec<_> = (0..6).filter_map(|_| receive(&mut zero, 103)).collect();
    assert_eq!(local.len(), 1);
    assert_eq!(
        TcpPacket::new_checked(&local[0][34..]).unwrap().src_port(),
        50000
    );
    assert_eq!(zero.ipv4_fragment_stats().unwrap().local, 1);

    enqueue(0, &split_ipv4(&data, 24, 1003)[0]);
    enqueue(0, &ordinary);
    assert!(receive(&mut zero, 104).is_none());
    assert_eq!(receive(&mut zero, 104).unwrap(), ordinary);
    drop((zero, one));
    assert_eq!(pool.avail_count(), available);
    Ok(())
}

fn reactor_preserves_monotonic_fragment_deadlines(
    port: &RingPort,
    pool: &Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<()> {
    let available = pool.avail_count();
    let mac = EthernetAddress(port.dev.mac_addr()?.addr_bytes);
    let mut config = fragment_config();
    config.reassembly.timeout_ms = 60_000;
    let mut endpoints = Ipv4FragmentDispatch::new(rss, config)?;
    let _receiver = endpoints.pop().unwrap();
    let mut device = DpdkDevice::new(
        RxQueue::new(port.dev.port_id(), 0),
        TxQueue::new(port.dev.port_id(), 0),
        pool.clone(),
        1500,
        2048,
    )
    .with_ipv4_fragment_dispatch(endpoints.pop().unwrap(), mac, SERVER)?;
    port.rx[0]
        .enqueue(Packet::new(
            pool,
            &split_ipv4(&tcp_frame(50009, mac), 24, 1100)[0],
        )?)
        .map_err(|_| "Clock test RX ring full")?;
    let now = Instant::from(std::time::Instant::now());
    assert!(receive(&mut device, now.total_millis()).is_none());
    assert_eq!(pool.avail_count(), available - 1);
    let iface = Interface::new(
        Config::new(mac.into()),
        &mut device,
        Instant::from(std::time::Instant::now()),
    );
    let mut reactor = Reactor::new(device, iface);
    assert_eq!(reactor.poll_delay(now), Some(Duration::from_millis(60_001)));
    let cancel = Rc::new(Cell::new(false));
    let mut reactor = Box::pin(reactor.run(cancel.clone()));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(reactor.as_mut().poll(&mut context).is_pending());
    assert_eq!(
        pool.avail_count(),
        available - 1,
        "Reactor mixed wall time with monotonic fragment deadlines"
    );
    cancel.set(true);
    assert!(reactor.as_mut().poll(&mut context).is_ready());
    drop(reactor);
    assert_eq!(pool.avail_count(), available);
    Ok(())
}

fn buffered_fragments_progress_during_tx_backpressure(
    port: &RingPort,
    pool: &Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<()> {
    let available = pool.avail_count();
    let mac = EthernetAddress(port.dev.mac_addr()?.addr_bytes);
    let mut endpoints = Ipv4FragmentDispatch::new(rss, fragment_config())?;
    let receiver = endpoints.pop().unwrap();
    let device = |queue| {
        DpdkDevice::new(
            RxQueue::new(port.dev.port_id(), queue),
            TxQueue::new(port.dev.port_id(), queue),
            pool.clone(),
            1500,
            2048,
        )
    };
    let mut zero = device(0).with_ipv4_fragment_dispatch(endpoints.pop().unwrap(), mac, SERVER)?;
    let mut one = device(1).with_ipv4_fragment_dispatch(receiver, mac, SERVER)?;
    let data = tcp_frame(50009, mac);
    let fragments = split_ipv4(&data, 24, 1200);
    let first = tcp_frame(50000, mac);
    let mut second = first.clone();
    second[38] = 1;
    let marker = [7; 60];
    let enqueue = |bytes: &[u8]| {
        port.rx[0]
            .enqueue(Packet::new(pool, bytes).unwrap())
            .unwrap_or_else(|_| panic!("Backpressure test RX ring full"));
    };
    enqueue(&marker);
    enqueue(&first);
    enqueue(&fragments[2]);
    enqueue(&second);
    enqueue(&fragments[1]);
    enqueue(&fragments[0]);
    assert_eq!(receive(&mut zero, 0).unwrap(), marker);
    assert!(port.rx[0].is_empty(), "Native burst was not buffered");

    for _ in 0..255 {
        port.tx[0]
            .enqueue(Packet::new(pool, &marker)?)
            .map_err(|_| "TX ring filled before its configured capacity")?;
    }

    assert!(port.tx[0].enqueue(Packet::new(pool, &marker)?).is_err());
    for _ in 0..256 {
        zero.transmit(Instant::from_millis(0))
            .expect("Software TX batch filled prematurely")
            .consume(marker.len(), |bytes| bytes.copy_from_slice(&marker));
    }
    assert!(zero.transmit(Instant::from_millis(0)).is_none());
    assert!(receive(&mut zero, 0).is_none());
    let completed =
        receive(&mut one, 0).expect("Buffered remote fragments stalled behind queue-zero TX");
    assert_eq!(&completed[34..], &data[34..]);
    assert_eq!(zero.ipv4_fragment_stats().unwrap().forwarded, 1);

    for fragment in split_ipv4(&data, 24, 1201) {
        enqueue(&fragment);
    }
    assert!(receive(&mut zero, 0).is_none());
    assert!(
        !port.rx[0].is_empty(),
        "RX refilled before retained ordinary packets drained"
    );
    assert!(receive(&mut one, 0).is_none());
    while port.tx[0].dequeue().is_some() {}
    assert_eq!(receive(&mut zero, 1).unwrap(), first);
    assert_eq!(receive(&mut zero, 1).unwrap(), second);
    for _ in 0..4 {
        assert!(receive(&mut zero, 1).is_none());
    }
    assert_eq!(&receive(&mut one, 1).unwrap()[34..], &data[34..]);
    assert_eq!(zero.ipv4_fragment_stats().unwrap().overflow, 0);
    assert_eq!(zero.ipv4_fragment_stats().unwrap().rejected, 0);
    drop((zero, one));
    while port.tx[0].dequeue().is_some() {}
    assert!(port.rx.iter().chain(&port.tx).all(|ring| ring.is_empty()));
    assert_eq!(pool.avail_count(), available);
    Ok(())
}

fn packet_arriving_during_arm_is_rechecked(
    port: &mut RingPort,
    pool: &Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<()> {
    use crate::TokioRuntime;
    use dpdk_net::api::rte::interrupt::{ArmResult, RxInterrupt};
    use dpdk_net::runtime::{NetworkPoller, RxSource};
    use dpdk_net_test::ring::PacketRing;
    use std::num::NonZeroU32;
    use std::os::fd::{AsFd, BorrowedFd};
    use std::task::{Context, Waker};

    struct InjectOnArm<'a> {
        rx: RxInterrupt,
        ring: &'a PacketRing,
        packet: Option<Packet>,
    }

    impl AsFd for InjectOnArm<'_> {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.rx.as_fd()
        }
    }

    impl RxSource for InjectOnArm<'_> {
        fn arm(&mut self) -> dpdk_net::api::Result<ArmResult> {
            // Publish between the empty first turn and enabling notifications.
            if let Some(packet) = self.packet.take() {
                assert!(self.ring.enqueue(packet).is_ok());
            }
            RxSource::arm(&mut self.rx)
        }

        fn finish(&mut self) -> dpdk_net::api::Result<()> {
            self.rx.finish()
        }

        fn close(self) -> dpdk_net::api::Result<()> {
            self.rx.close()
        }
    }

    let (network, mut workers) = prepare_software_model(port, pool.clone(), rss)?.prepare()?;
    let worker = workers.remove(0);
    let reactor = network.create_reactor(worker.queue, worker.arp, worker.fragments);
    let source = InjectOnArm {
        rx: unsafe { RxInterrupt::register_port(&port.dev)? }.remove(0),
        ring: &port.rx[0],
        packet: Some(Packet::new(pool, &[0; 60])?),
    };
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let _enter = runtime.enter();
    let registration = RxRegistration::new(source, NonZeroU32::MIN);
    let mut driver = NetworkPoller::new(TokioRuntime, reactor, Some(registration))?;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(driver.poll_network(&mut cx)?.is_ready());
    assert!(port.rx[0].is_empty());
    driver.resume(&mut cx)?;
    assert!(driver.poll_network(&mut cx)?.is_pending());
    driver.resume(&mut cx)?;
    driver.close()
}

fn worker_rearms_after_timer_and_rx_wakes(
    port: &mut RingPort,
    pool: &Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<()> {
    use crate::TokioRuntime;
    use dpdk_net::runtime::NetworkPoller;
    use std::task::{Context, Wake, Waker};
    use tokio::time::{advance, timeout};

    struct WakeSignal(tokio::sync::Notify);
    impl Wake for WakeSignal {
        fn wake(self: Arc<Self>) {
            self.0.notify_one();
        }
    }

    let mut setup = prepare_software_model(port, pool.clone(), rss)?;
    setup.arp_queue = 1;
    let reply = dpdk_net_test::util::build_arp_reply(
        setup.mac.0,
        SERVER.octets(),
        [2, 0, 0, 0, 0, 2],
        PEER.octets(),
    );
    setup.interrupts = unsafe { PollMode::Interrupt.register_port(&port.dev)? };
    let (network, mut workers) = setup.prepare()?;
    let worker = workers.remove(0);
    let reactor = network.create_reactor(worker.queue, worker.arp, worker.fragments);
    let producer = workers.remove(0);
    let mut peer = network.create_reactor(producer.queue, producer.arp, producer.fragments);
    Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()?
        .block_on(async {
            let mut driver = NetworkPoller::new(TokioRuntime, reactor, worker.interrupt)?;
            driver.probe()?;
            // Put Tokio well ahead of wall time. A wall-clock safety deadline
            // would now expire immediately instead of parking the worker.
            advance(Duration::from_secs(1)).await;
            for inject in [false, true, true, false] {
                // Only the driver's waker can complete this notification.
                let signal = Arc::new(WakeSignal(tokio::sync::Notify::new()));
                let waker = Waker::from(signal.clone());
                let mut cx = Context::from_waker(&waker);
                let start = tokio::time::Instant::now();
                assert!(driver.poll_network(&mut cx)?.is_pending());
                if inject {
                    port.rx[0]
                        .enqueue(Packet::new(pool, &[0; 60])?)
                        .map_err(|_| "RX ring full")?;
                    // Let the I/O driver run without advancing to the safety timer.
                    tokio::task::yield_now().await;
                }
                timeout(Duration::from_secs(1), signal.0.notified()).await?;
                if inject {
                    assert!(start.elapsed().is_zero(), "Timer masked a missed RX wake");
                } else {
                    assert!(start.elapsed() >= Duration::from_millis(10));
                }
                driver.resume(&mut cx)?;
                if inject {
                    assert!(driver.poll_network(&mut cx)?.is_ready());
                    assert!(port.rx[0].is_empty());
                }
            }
            // Queue 0 must wake on the copied reply alone, without RX or a timer.
            let signal = Arc::new(WakeSignal(tokio::sync::Notify::new()));
            let waker = Waker::from(signal.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(driver.poll_network(&mut cx)?.is_pending());
            let start = tokio::time::Instant::now();
            port.rx[1]
                .enqueue(Packet::new(pool, &reply)?)
                .map_err(|_| "ARP producer ring full")?;
            peer.poll_turn(Instant::from(start.into_std()));
            timeout(Duration::from_secs(1), signal.0.notified()).await?;
            assert!(start.elapsed().is_zero(), "Timer masked a missed ARP wake");
            driver.resume(&mut cx)?;
            assert!(driver.poll_network(&mut cx)?.is_ready());
            driver.handle().shutdown_sockets();
            let mut cx = Context::from_waker(Waker::noop());
            assert!(driver.poll_network(&mut cx)?.is_ready());
            driver.close()
        })
}

fn sleeping_owner_expires_fragments_after_callback_returns(
    port: &mut RingPort,
    pool: &Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<()> {
    let available = pool.avail_count();
    let mut setup = prepare_software_model(port, pool.clone(), rss)?;
    setup.interrupts = unsafe { PollMode::Interrupt.register_port(&port.dev)? };
    let fragments = split_ipv4(&tcp_frame(50009, setup.mac), 24, 1300);
    port.rx[0]
        .enqueue(Packet::new(pool, &fragments[0])?)
        .map_err(|_| "Idle expiry RX ring full")?;
    assert_eq!(pool.avail_count(), available - 1);

    // Neither queue receives a notification. Queue zero's own deadline must
    // release the retained packet while queue one's callback keeps it alive.
    let pool = pool.clone();
    run_workers(setup, move |ctx| {
        let pool = pool.clone();
        async move {
            if ctx.queue_id == 1 {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while pool.avail_count() != available {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("Idle reassembly owner missed the expiry timer");
            }
        }
    })
}

async fn serve(
    ctx: WorkerContext,
    ready: std::sync::mpsc::Sender<u16>,
    zero_finished: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    served: Arc<[AtomicUsize; 2]>,
) -> dpdk_net::Result<()> {
    let mut listener = TcpListener::bind(&ctx.reactor, 8080, 4096, 4096)?;
    ready.send(ctx.queue_id)?;
    for (port, _) in FLOWS.iter().filter(|(_, queue)| *queue == ctx.queue_id) {
        let stream = listener.accept().await?;
        for round in 0..2 {
            let mut request = [0; 32];
            let mut received = 0;
            while received < request.len() {
                let count = stream.recv(&mut request[received..]).await?;
                if count == 0 {
                    return Err("Peer closed before the complete fragmented request".into());
                }
                received += count;
            }
            if request != message(*port, round) {
                return Err("Fragmented request reached the wrong flow or changed bytes".into());
            }
            stream.send(&request).await?;
        }
        stream.close().await?;
        served[usize::from(ctx.queue_id)].fetch_add(1, Ordering::AcqRel);
    }
    if ctx.queue_id == 0 {
        zero_finished.store(true, Ordering::Release);
        // The shared runner, not this application closure, keeps fragment/ARP
        // service alive while worker one's application is still running.
        return Ok(());
    }
    while !finished.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
    Ok(())
}

struct Peer {
    server: Arc<RingPort>,
    port: Arc<RingPort>,
    pool: Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
    device: DpdkDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    zero_finished: Arc<AtomicBool>,
    next_id: u16,
    fragmented_data: usize,
    fragmented_syn: usize,
    injected_bad: bool,
}

impl Peer {
    fn new(
        server: Arc<RingPort>,
        port: Arc<RingPort>,
        pool: Arc<MemPool>,
        rss: Arc<Ipv4TcpRss>,
        zero_finished: Arc<AtomicBool>,
    ) -> Self {
        let mut device = DpdkDevice::new(
            RxQueue::new(port.dev.port_id(), 0),
            TxQueue::new(port.dev.port_id(), 0),
            pool.clone(),
            1500,
            2048,
        );
        let mut iface = Interface::new(
            Config::new(EthernetAddress([2, 0, 0, 0, 0, 2]).into()),
            &mut device,
            Instant::from(std::time::Instant::now()),
        );
        iface.update_ip_addrs(|addresses| {
            addresses.push(IpCidr::new(PEER.into(), 24)).unwrap();
        });
        Self {
            server,
            port,
            pool,
            rss,
            device,
            iface,
            sockets: SocketSet::new(vec![]),
            zero_finished,
            next_id: 1,
            fragmented_data: 0,
            fragmented_syn: 0,
            injected_bad: false,
        }
    }

    fn enqueue(&self, bytes: &[u8], queue: u16) -> dpdk_net::Result<()> {
        let actual = self
            .server
            .inject(Packet::new(&self.pool, bytes)?)
            .map_err(|_| "Server RX ring unexpectedly full")?;
        assert_eq!(actual, queue, "Unexpected PMD fragment steering");
        Ok(())
    }

    fn fragments(&mut self, bytes: &[u8], chunk: usize) -> Vec<Vec<u8>> {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap();
        split_ipv4(bytes, chunk, id)
    }

    fn pump(&mut self) -> dpdk_net::Result<()> {
        while let Some(packet) = self.port.tx[0].dequeue() {
            let bytes = packet.mbuf.data();
            let ethernet = EthernetFrame::new_checked(bytes)?;
            if ethernet.ethertype() == EthernetProtocol::Arp {
                self.enqueue(bytes, 0)?;
                continue;
            }
            let ip = Ipv4Packet::new_checked(ethernet.payload())?;
            let tcp = TcpPacket::new_checked(ip.payload())?;
            let source_port = tcp.src_port();
            let expected = FLOWS
                .iter()
                .find(|(port, _)| *port == source_port)
                .ok_or("Unknown peer TCP flow")?
                .1;
            let queue = self
                .rss
                .queue(ip.src_addr(), ip.dst_addr(), source_port, tcp.dst_port());
            assert_eq!(queue, expected);
            let data = !tcp.payload().is_empty();
            if expected == 1 && (data || (source_port == 50011 && tcp.syn())) {
                assert!(self.zero_finished.load(Ordering::Acquire));
                if data {
                    self.fragmented_data += 1;
                } else {
                    self.fragmented_syn += 1;
                }
                let chunk = if data { 24 } else { 8 };
                if data && !self.injected_bad {
                    self.injected_bad = true;
                    let mut corrupted = bytes.to_vec();
                    *corrupted.last_mut().unwrap() ^= 1;
                    for fragment in self.fragments(&corrupted, chunk) {
                        self.enqueue(&fragment, 0)?;
                    }
                    // Leave a different datagram incomplete; it must not block
                    // this flow and must be released by expiry or shutdown.
                    let incomplete = self.fragments(bytes, chunk);
                    self.enqueue(&incomplete[0], 0)?;
                }
                for fragment in self.fragments(bytes, chunk).iter().rev() {
                    self.enqueue(fragment, 0)?;
                }
            } else {
                self.enqueue(bytes, queue)?;
            }
        }
        for (queue, ring) in self.server.tx.iter().enumerate() {
            while let Some(packet) = ring.dequeue() {
                let ethernet = EthernetFrame::new_checked(packet.mbuf.data())?;
                if ethernet.ethertype() == EthernetProtocol::Ipv4 {
                    let ip = Ipv4Packet::new_checked(ethernet.payload())?;
                    let tcp = TcpPacket::new_checked(ip.payload())?;
                    assert!(!tcp.rst(), "Server emitted a reset from worker {queue}");
                    let expected = FLOWS
                        .iter()
                        .find(|(port, _)| *port == tcp.dst_port())
                        .ok_or("Unknown server TCP flow")?
                        .1;
                    assert_eq!(queue, usize::from(expected), "Wrong-worker TCP output");
                }
                self.port.rx[0]
                    .enqueue(packet)
                    .map_err(|_| "Peer RX ring unexpectedly full")?;
            }
        }
        Ok(())
    }

    fn poll(&mut self, deadline: WallInstant) -> dpdk_net::Result<()> {
        if WallInstant::now() >= deadline {
            return Err("Fragmented TCP peer timed out".into());
        }
        self.iface.poll(
            Instant::from(std::time::Instant::now()),
            &mut self.device,
            &mut self.sockets,
        );
        self.pump()?;
        std::thread::yield_now();
        Ok(())
    }

    fn exchange(&mut self, port: u16) -> dpdk_net::Result<()> {
        let deadline = WallInstant::now() + Duration::from_secs(5);
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 4096]),
            tcp::SocketBuffer::new(vec![0; 4096]),
        );
        socket.connect(self.iface.context(), (IpAddress::Ipv4(SERVER), 8080), port)?;
        let handle = self.sockets.add(socket);
        while self.sockets.get::<tcp::Socket>(handle).state() != tcp::State::Established {
            self.poll(deadline)?;
            if self.sockets.get::<tcp::Socket>(handle).state() == tcp::State::Closed {
                return Err("Fragmented connection closed before establishment".into());
            }
        }
        for round in 0..2 {
            let request = message(port, round);
            let mut sent = 0;
            while sent < request.len() {
                let socket = self.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_send() {
                    sent += socket.send_slice(&request[sent..])?;
                }
                self.poll(deadline)?;
            }
            let mut response = [0; 32];
            let mut received = 0;
            while received < response.len() {
                self.poll(deadline)?;
                let socket = self.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_recv() {
                    received += socket.recv_slice(&mut response[received..])?;
                } else if !socket.may_recv() {
                    return Err("Server closed before complete fragmented echo".into());
                }
            }
            assert_eq!(response, request);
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

    fn run(mut self) -> dpdk_net::Result<()> {
        self.exchange(50000)?;
        let deadline = WallInstant::now() + Duration::from_secs(5);
        while !self.zero_finished.load(Ordering::Acquire) {
            self.poll(deadline)?;
        }
        self.exchange(50009)?;
        self.exchange(50011)?;
        let deadline = WallInstant::now() + Duration::from_secs(5);
        for _ in 0..8 {
            self.poll(deadline)?;
        }
        assert!(self.fragmented_data >= 4);
        assert!(self.fragmented_syn >= 1);
        assert!(self.injected_bad);
        Ok(())
    }
}

// Keep other Tokio runtimes out of the process-wide descriptor snapshots.
#[test]
#[serial_test::serial(interrupt_fds)]
fn fragments_on_zero_reach_tcp_owner_after_zero_application_returns() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(60))?;
    let name = format!("frag_app_{}", std::process::id());
    let _eal = init_eal(&name, 2)?;
    let ports_before = EthDev::count_avail();
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(4095)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let mut server = RingPort::new(&name, 2, 256, &pool, Some(&pool))?;
    server.start_with_interrupts(&pool)?;
    let mut peer_port = RingPort::new(
        &format!("frag_peer_{}", std::process::id()),
        1,
        256,
        &pool,
        Some(&pool),
    )?;
    peer_port.start(&pool)?;
    let (_, key) = server.dev.rss_hash_conf()?;
    let rss = Arc::new(Ipv4TcpRss::new(&key, server.dev.query_rss_reta()?, 2)?);

    lifecycle::reject_unregistered_caller();
    lifecycle::unlaunched_runner_closes_device(&pool)?;
    lifecycle::reject_unrelated_interrupt_port(&pool)?;
    lifecycle::callback_drop_closes_device(&pool)?;
    lifecycle::peer_exit_cancels_workers(&pool)?;
    lifecycle::cancel_before_runtime_drop(&server, &pool, rss.clone())?;
    lifecycle::late_reply_during_drain(&server, &pool, rss.clone())?;

    let wrong = Arc::new(Ipv4TcpRss::new(&RSS_KEY_40, vec![0; 128], 1)?);
    let invalid = prepare_software_model(&server, pool.clone(), wrong)?;
    assert!(
        run_workers(invalid, |_| async {
            panic!("Invalid steering launched an application worker");
        })
        .is_err()
    );
    let setup = prepare_software_model(&server, pool.clone(), rss.clone())?;
    let mut invalid_pool = prepare_software_model(&server, pool.clone(), rss.clone())?;
    invalid_pool
        .fragments
        .as_mut()
        .unwrap()
        .config
        .reassembly
        .reserve_mbufs = u32::MAX;
    assert!(
        run_workers(invalid_pool, |_| async {
            panic!("Invalid pool limits launched an application worker");
        })
        .is_err()
    );
    device_ingress_contracts(&server, &pool, rss.clone())?;
    reactor_preserves_monotonic_fragment_deadlines(&server, &pool, rss.clone())?;
    buffered_fragments_progress_during_tx_backpressure(&server, &pool, rss.clone())?;
    packet_arriving_during_arm_is_rechecked(&mut server, &pool, rss.clone())?;
    worker_rearms_after_timer_and_rx_wakes(&mut server, &pool, rss.clone())?;
    sleeping_owner_expires_fragments_after_callback_returns(&mut server, &pool, rss.clone())?;
    let server = Arc::new(server);
    let peer_port = Arc::new(peer_port);
    let zero_finished = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let served = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let (ready, receiver) = std::sync::mpsc::channel();
    let controller = {
        let server = server.clone();
        let port = peer_port.clone();
        let pool = pool.clone();
        let zero_finished = zero_finished.clone();
        let finished = finished.clone();
        std::thread::spawn(move || {
            let mut queues = vec![
                receiver
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap_or_else(|error| fail(error)),
                receiver
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap_or_else(|error| fail(error)),
            ];
            queues.sort();
            assert_eq!(queues, vec![0, 1]);
            Peer::new(server, port, pool, rss, zero_finished)
                .run()
                .unwrap_or_else(|error| fail(error));
            finished.store(true, Ordering::Release);
        })
    };
    let reports = served.clone();
    run_workers(setup, move |ctx| {
        let ready = ready.clone();
        let zero_finished = zero_finished.clone();
        let finished = finished.clone();
        let served = served.clone();
        async move {
            serve(ctx, ready, zero_finished, finished, served)
                .await
                .unwrap_or_else(|error| fail(error));
        }
    })
    .unwrap_or_else(|error| fail(error));
    controller
        .join()
        .unwrap_or_else(|_| fail("Peer controller panicked"));
    assert_eq!(reports[0].load(Ordering::Acquire), 1);
    assert_eq!(reports[1].load(Ordering::Acquire), 2);
    let mut server = Arc::try_unwrap(server).unwrap_or_else(|_| panic!("Server handles escaped"));
    let mut peer_port =
        Arc::try_unwrap(peer_port).unwrap_or_else(|_| panic!("Peer handles escaped"));
    server.close()?;
    peer_port.close()?;
    drop((server, peer_port));
    assert_eq!(
        pool.avail_count(),
        available,
        "Fragment service leaked mbufs"
    );
    assert_eq!(EthDev::count_avail(), ports_before);
    drop(pool);
    // DPDK cannot be reinitialized or move its main lcore to another test thread.
    tcp_rss::rss_clients_follow_reverse_tuple_and_keep_queue_zero_alive()?;
    tcp_rss::group_shutdown_cancels_tasks_and_reports_escaped_sockets()?;
    for mode in [PollMode::Busy, PollMode::Interrupt] {
        let before = interrupt_fd_counts()?;
        tcp_rss::busy_worker_launch_does_not_join_unrelated_work(mode)?;
        assert_eq!(
            interrupt_fd_counts()?,
            before,
            "{mode:?} launch leaked RX descriptors"
        );
        tcp_rss::unsupported_startup_and_worker_panic_fail_closed(mode)?;
        assert_eq!(
            interrupt_fd_counts()?,
            before,
            "{mode:?} panic leaked RX descriptors"
        );
        assert_eq!(EthDev::count_avail(), ports_before);
    }
    udp_rss::clients_follow_udp_reverse_tuples(true, PollMode::Busy)?;
    for mode in [
        PollMode::Busy,
        PollMode::Interrupt,
        PollMode::Adaptive {
            idle_poll_threshold: std::num::NonZeroU32::new(3).unwrap(),
        },
    ] {
        udp_rss::clients_follow_udp_reverse_tuples(false, mode)?;
    }
    Ok(())
}
