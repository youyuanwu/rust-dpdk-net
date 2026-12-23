//! Ring-backed native PMD queue transport and interrupt registration.

use arrayvec::ArrayVec;
use dpdk_net::api::Errno;
use dpdk_net::api::rte::eth::{EthDev, EthDevBuilder, RSS_KEY_40};
use dpdk_net::api::rte::interrupt::{ArmResult, RxInterrupt};
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::api::rte::mbuf::Mbuf;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net_sys::ffi;
use dpdk_net_test::eal::init_eal;
use dpdk_net_test::ring::{InterruptMode, Packet, RingPort};
use dpdk_net_test::watchdog::Watchdog;
use std::os::fd::AsRawFd;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const QUEUES: u16 = 2;
const PACKETS: u8 = 3;
const RING_SIZE: u32 = 8;

fn payload(queue: u16, sequence: u8) -> [u8; 60] {
    let mut bytes = [sequence ^ 0xa5; 60];
    bytes[0] = u8::try_from(queue).expect("Queue ID exceeds fixture payload field");
    bytes[1] = sequence;
    bytes
}

fn transfer_packets(port: &RingPort, queue: u16) -> Result<u32, String> {
    let lcore = Lcore::current().ok_or("Queue transfer is not running on an EAL lcore")?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let rx = RxQueue::new(port.dev.port_id(), queue);
    let tx = TxQueue::new(port.dev.port_id(), queue);
    let mut packets = ArrayVec::<Mbuf, 8>::new();
    while packets.len() < usize::from(PACKETS) {
        rx.rx(&mut packets);
        if Instant::now() >= deadline {
            return Err(format!("Queue {queue} timed out receiving packets"));
        }
        std::thread::yield_now();
    }
    if packets.len() != usize::from(PACKETS) {
        return Err(format!("Queue {queue} received unexpected extra packets"));
    }
    for (sequence, packet) in (0..PACKETS).zip(&packets) {
        if packet.data() != payload(queue, sequence) {
            return Err(format!(
                "Queue {queue} received incorrect packet {sequence}"
            ));
        }
    }
    while !packets.is_empty() {
        tx.tx(&mut packets);
        if Instant::now() >= deadline {
            return Err(format!("Queue {queue} timed out transmitting packets"));
        }
        std::thread::yield_now();
    }
    Ok(lcore.id())
}

fn readable(rx: &RxInterrupt) -> bool {
    fd_readable(rx.as_raw_fd())
}

fn fd_readable(fd: i32) -> bool {
    let mut fd = nix::libc::pollfd {
        fd,
        events: nix::libc::POLLIN,
        revents: 0,
    };
    assert!(unsafe { nix::libc::poll(&mut fd, 1, 0) } >= 0);
    fd.revents & nix::libc::POLLIN != 0
}

fn rx_interrupts_are_one_shot(
    port: &RingPort,
    pool: &Arc<MemPool>,
    mode: InterruptMode,
) -> dpdk_net::Result<()> {
    let mut interrupts = unsafe { RxInterrupt::register_port(&port.dev)? };
    let queue_fd =
        |queue| unsafe { ffi::rte_eth_dev_rx_intr_ctl_q_get_fd(port.dev.port_id(), queue) };
    let enqueue = |queue: usize| -> dpdk_net::Result<()> {
        port.rx[queue]
            .enqueue(Packet::new(pool, b"RX")?)
            .map_err(|_| "RX ring full".into())
    };

    // A packet published before arm is found by the worker's recheck.
    enqueue(0)?;
    assert_eq!(interrupts[0].arm()?, ArmResult::Armed);
    assert!(port.rx[0].dequeue().is_some());
    assert!(!readable(&interrupts[0]));
    interrupts[0].finish()?;

    assert_eq!(interrupts[0].arm()?, ArmResult::Armed);
    assert_eq!(interrupts[1].arm()?, ArmResult::Armed);
    enqueue(0)?;
    enqueue(0)?;
    assert!(!readable(&interrupts[1]), "Wrong queue signaled");
    assert!(readable(&interrupts[0]));
    interrupts[1].finish()?;
    assert_eq!(port.rx[1].rx_completion_ack_count(), 0);
    interrupts[0].finish()?;
    let completion = mode == InterruptMode::Completion;
    assert_eq!(
        port.rx[0].rx_completion_ack_count(),
        usize::from(completion)
    );
    assert!(!readable(&interrupts[0]));
    assert!(!fd_readable(queue_fd(0)), "RX notification left unread");
    assert!(port.rx[0].dequeue().is_some());
    assert!(port.rx[0].dequeue().is_some());

    assert_eq!(interrupts[0].arm()?, ArmResult::Armed);
    enqueue(0)?;
    enqueue(1)?;
    assert!(readable(&interrupts[0]), "Rearm missed a packet");
    // Queue 1 woke without RX. A completion can arrive after that empty disable.
    if completion {
        assert!(readable(&interrupts[1]));
        assert_eq!(interrupts[1].arm()?, ArmResult::Retry);
        assert_eq!(port.rx[1].rx_completion_ack_count(), 1);
        assert!(!fd_readable(queue_fd(1)), "Late completion left unread");
    }
    assert!(!readable(&interrupts[1]));
    interrupts[0].finish()?;
    assert!(port.rx[0].dequeue().is_some());
    assert!(port.rx[1].dequeue().is_some());
    assert_eq!(interrupts[1].arm()?, ArmResult::Armed);
    enqueue(1)?;
    assert!(readable(&interrupts[1]));
    interrupts[1].finish()?;
    assert!(port.rx[1].dequeue().is_some());
    for ring in &port.rx {
        assert_eq!(
            ring.rx_completion_ack_count(),
            if completion { 2 } else { 0 }
        );
    }
    Ok(())
}

fn cross_pool_tx_backpressure(destination: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let source = Arc::new(MemPool::create(
        "tx_src",
        &MemPoolConfig::new()
            .num_mbufs(127)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let mut port = RingPort::new("tx_copy", 1, 4, destination, None)?;
    port.start(&source)?;
    let tx = TxQueue::new(port.dev.port_id(), 0);
    let available = (source.avail_count(), destination.avail_count());
    let mut batch = ArrayVec::<Mbuf, 4>::new();
    for byte in 0..4 {
        batch.push(Packet::new(&source, &[byte])?.mbuf);
    }
    let last = batch[3].as_ptr();
    // A four-slot DPDK ring has room for three copies. The rejected copy
    // must be freed without consuming the corresponding original.
    assert_eq!(tx.tx(&mut batch), 3);
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].as_ptr(), last);
    assert_eq!(source.avail_count(), available.0 - 1);
    assert_eq!(destination.avail_count(), available.1 - 3);
    for byte in 0..3 {
        assert_eq!(port.tx[0].dequeue().unwrap().mbuf.data(), &[byte]);
    }

    let held: Vec<_> = std::iter::from_fn(|| destination.try_alloc()).collect();
    assert_eq!(destination.avail_count(), 0);
    assert_eq!(tx.tx(&mut batch), 0);
    assert!(port.tx[0].is_empty());
    assert_eq!(batch[0].as_ptr(), last);
    assert_eq!(batch[0].data(), &[3]);
    drop(held);
    assert_eq!(tx.tx(&mut batch), 1);
    assert!(batch.is_empty());
    assert_eq!(port.tx[0].dequeue().unwrap().mbuf.data(), &[3]);
    assert_eq!((source.avail_count(), destination.avail_count()), available);
    port.close()
}

fn run_scenario() -> dpdk_net::Result<()> {
    let name = format!("mq_{}", std::process::id());
    let _eal = init_eal(&name, QUEUES)?;
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(127)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let available = pool.avail_count();
    let ports_before = EthDev::count_avail();
    cross_pool_tx_backpressure(&pool)?;
    let mut port = RingPort::new(&name, QUEUES, RING_SIZE, &pool, Some(&pool))?;
    port.start(&pool)?;
    // Both builders must leave the running port usable for the transfers below.
    for builder in [
        EthDevBuilder::new(port.dev.port_id()).rx_interrupts(),
        EthDevBuilder::new(port.dev.port_id()).strict_rss(),
    ] {
        assert_eq!(builder.build(&pool).err(), Some(Errno::EBUSY));
    }
    let port = Arc::new(port);
    for queue in 0..QUEUES {
        for sequence in 0..PACKETS {
            port.rx[usize::from(queue)]
                .enqueue(Packet::new(&pool, &payload(queue, sequence))?)
                .unwrap_or_else(|_| panic!("Queue {queue} unexpectedly full"));
        }
    }

    let worker = Lcore::workers().next().ok_or("Missing worker lcore")?;
    let (sender, receiver) = mpsc::channel();
    let worker_port = port.clone();
    worker.launch(move || {
        let result = transfer_packets(&worker_port, 1);
        let code = if result.is_ok() { 0 } else { -1 };
        if sender.send(result).is_err() {
            eprintln!("Queue 1 could not report its result");
            return -1;
        }
        code
    })?;
    let main_result = transfer_packets(&port, 0);
    let worker_code = worker.wait();
    let worker_result = receiver.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(main_result?, Lcore::main().id());
    assert_eq!(worker_result?, worker.id());
    assert_eq!(worker_code, 0, "Worker failed to transfer packets");

    for queue in 0..QUEUES {
        for sequence in 0..PACKETS {
            let packet = port.tx[usize::from(queue)]
                .dequeue()
                .ok_or("Missing transmitted packet")?;
            assert_eq!(packet.mbuf.data(), payload(queue, sequence));
        }
        assert!(port.tx[usize::from(queue)].dequeue().is_none());
        assert!(port.rx[usize::from(queue)].dequeue().is_none());
    }
    assert_eq!(pool.avail_count(), available);
    let mut port =
        Arc::try_unwrap(port).unwrap_or_else(|_| panic!("Worker retained the ring fixture"));
    port.close()?;
    drop(port);
    assert_eq!(EthDev::count_avail(), ports_before);

    // Reusing the names proves that native device and ring registrations were removed.
    let mut completion = RingPort::new_with_interrupt_mode(
        &name,
        QUEUES,
        RING_SIZE,
        &pool,
        Some(&pool),
        InterruptMode::Completion,
    )?;
    completion.start_with_interrupts(&pool)?;
    rx_interrupts_are_one_shot(&completion, &pool, InterruptMode::Completion)?;
    completion.close()?;
    drop(completion);
    let mut port = RingPort::new(&name, QUEUES, RING_SIZE, &pool, Some(&pool))?;
    port.start_with_interrupts(&pool)?;
    rx_interrupts_are_one_shot(&port, &pool, InterruptMode::Mask)?;
    let mut interrupts = unsafe { RxInterrupt::register_port(&port.dev)? };
    for sequence in 0..RING_SIZE - 1 {
        port.rx[0]
            .enqueue(Packet::new(&pool, &[u8::try_from(sequence)?])?)
            .unwrap_or_else(|_| panic!("Ring filled before reaching its capacity"));
    }
    assert_eq!(interrupts[0].arm()?, ArmResult::Armed);
    let rejected = match port.rx[0].enqueue(Packet::new(&pool, b"unsent")?) {
        Ok(()) => panic!("Full ring accepted an extra packet"),
        Err(packet) => packet,
    };
    assert!(!readable(&interrupts[0]), "Failed enqueue signaled RX");
    interrupts[0].finish()?;
    assert_eq!(rejected.mbuf.data(), b"unsent");
    assert_eq!(pool.avail_count(), available - RING_SIZE);
    drop(rejected);
    assert_eq!(interrupts[1].arm()?, ArmResult::Armed);
    port.tx[1]
        .enqueue(Packet::new(&pool, b"pending TX")?)
        .unwrap_or_else(|_| panic!("Empty TX ring rejected a packet"));
    assert!(!readable(&interrupts[1]), "TX signaled RX");
    interrupts[1].finish()?;
    drop(interrupts);
    port.close()?;
    drop(port);
    assert_eq!(pool.avail_count(), available, "Fixture leaked queued mbufs");
    assert_eq!(EthDev::count_avail(), ports_before);
    Ok(())
}

#[test]
fn multiqueue_ring_transport() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(20))?;
    run_scenario()
}

#[test]
fn software_rss_known_vector() {
    // IPv4/TCP vector from the Intel 82599 RSS verification suite.
    let mut tuple = [
        u32::from_be_bytes([66, 9, 149, 187]),
        u32::from_be_bytes([161, 142, 100, 80]),
        (2794 << 16) | 1766,
    ];
    let key: Vec<u32> = RSS_KEY_40
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32::from_ne_bytes(*bytes))
        .collect();
    for (length, expected) in [(2, 0x323e8fc2), (3, 0x51ccc178)] {
        let hash = unsafe { ffi::rust_softrss(tuple.as_mut_ptr(), length, key.as_ptr().cast()) };
        assert_eq!(hash, expected);
    }
}
