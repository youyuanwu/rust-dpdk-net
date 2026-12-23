//! Ring-backed queue transport, not RSS distribution or TCP integration.

use arrayvec::ArrayVec;
use dpdk_net::api::Errno;
use dpdk_net::api::rte::eth::{EthDev, EthDevBuilder, RSS_KEY_40};
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::api::rte::mbuf::Mbuf;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net_sys::ffi;
use dpdk_net_test::eal::init_eal;
use dpdk_net_test::ring::{Packet, RingPort};
use dpdk_net_test::watchdog::Watchdog;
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

fn rx_interrupts_are_one_shot(port: &mut RingPort, pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut interrupts = port.enable_rx_interrupts()?;
    assert!(port.enable_rx_interrupts().is_err());
    let enqueue = |queue: usize| -> dpdk_net::Result<()> {
        port.rx[queue]
            .enqueue(Packet::new(pool, b"RX")?)
            .map_err(|_| "RX ring full".into())
    };

    // A packet published before arm is found by the worker's recheck.
    enqueue(0)?;
    interrupts[0].arm()?;
    assert!(port.rx[0].dequeue().is_some());
    assert_eq!(interrupts[0].finish()?, 0);

    interrupts[0].arm()?;
    interrupts[1].arm()?;
    enqueue(0)?;
    enqueue(0)?;
    assert_eq!(interrupts[1].finish()?, 0, "Wrong queue signaled");
    assert_eq!(interrupts[0].finish()?, 1, "Burst was not coalesced");
    assert!(port.rx[0].dequeue().is_some());
    assert!(port.rx[0].dequeue().is_some());

    interrupts[0].arm()?;
    enqueue(0)?;
    enqueue(1)?;
    assert_eq!(interrupts[0].finish()?, 1, "Rearm missed a packet");
    assert_eq!(interrupts[1].finish()?, 0, "Finish left the queue armed");
    assert!(port.rx[0].dequeue().is_some());
    assert!(port.rx[1].dequeue().is_some());
    Ok(())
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
            // The fixture's owning pool guard remains alive throughout the copy.
            let packet = unsafe { port.tx[usize::from(queue)].dequeue_bytes() }
                .ok_or("Missing transmitted packet")?;
            assert_eq!(packet, payload(queue, sequence));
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
    let mut port = RingPort::new(&name, QUEUES, RING_SIZE, &pool, Some(&pool))?;
    rx_interrupts_are_one_shot(&mut port, &pool)?;
    let mut interrupts = port.enable_rx_interrupts()?;
    port.start(&pool)?;
    for sequence in 0..RING_SIZE - 1 {
        port.rx[0]
            .enqueue(Packet::new(&pool, &[u8::try_from(sequence)?])?)
            .unwrap_or_else(|_| panic!("Ring filled before reaching its capacity"));
    }
    interrupts[0].arm()?;
    let rejected = match port.rx[0].enqueue(Packet::new(&pool, b"unsent")?) {
        Ok(()) => panic!("Full ring accepted an extra packet"),
        Err(packet) => packet,
    };
    assert_eq!(interrupts[0].finish()?, 0, "Failed enqueue signaled RX");
    assert_eq!(rejected.mbuf.data(), b"unsent");
    assert_eq!(pool.avail_count(), available - RING_SIZE);
    drop(rejected);
    interrupts[1].arm()?;
    port.tx[1]
        .enqueue(Packet::new(&pool, b"pending TX")?)
        .unwrap_or_else(|_| panic!("Empty TX ring rejected a packet"));
    assert_eq!(interrupts[1].finish()?, 0, "TX signaled RX");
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
