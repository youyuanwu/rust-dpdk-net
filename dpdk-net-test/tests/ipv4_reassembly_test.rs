//! Native reassembly without attaching fragments to live device ingress.

use dpdk_net::api::rte::mbuf::Mbuf;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::device::{Ipv4Reassembler, Ipv4ReassemblyConfig, Ipv4ReassemblyError as Error};
use dpdk_net_sys::ffi;
use dpdk_net_test::eal::init_eal;
use dpdk_net_test::watchdog::Watchdog;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Address, Ipv4Packet,
    TcpPacket,
};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

const LOCAL_MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 1]);
const PEER_MAC: EthernetAddress = EthernetAddress([2, 0, 0, 0, 0, 2]);
const LOCAL_IP: Ipv4Address = Ipv4Address::new(10, 81, 0, 1);
const PEER_IP: Ipv4Address = Ipv4Address::new(10, 81, 0, 2);

fn config() -> Ipv4ReassemblyConfig {
    Ipv4ReassemblyConfig {
        max_datagrams: 4,
        max_fragments: Ipv4Reassembler::MAX_FRAGMENTS,
        max_packet_len: 65535,
        max_retained_bytes: 4 * 1024 * 1024,
        reserve_mbufs: 4,
        timeout_ms: 100,
    }
}

fn reassembler(pool: &Arc<MemPool>, config: Ipv4ReassemblyConfig) -> Ipv4Reassembler {
    Ipv4Reassembler::new(pool.clone(), LOCAL_MAC, LOCAL_IP, config).unwrap()
}

fn segment(length: usize) -> Vec<u8> {
    let mut bytes: Vec<_> = (0..length).map(|index| (index % 251) as u8).collect();
    bytes[..20].fill(0);
    let mut tcp = TcpPacket::new_unchecked(&mut bytes);
    tcp.set_src_port(50001);
    tcp.set_dst_port(8080);
    tcp.set_header_len(20);
    tcp.fill_checksum(&PEER_IP.into(), &LOCAL_IP.into());
    bytes
}

fn fragment(pool: &MemPool, id: u16, segment: &[u8], range: Range<usize>, more: bool) -> Mbuf {
    // Include Ethernet padding to exercise its removal during assembly.
    let length = 14 + 20 + range.len();
    let mut bytes = vec![0; length.max(60)];
    let mut ethernet = EthernetFrame::new_unchecked(&mut bytes);
    ethernet.set_src_addr(PEER_MAC);
    ethernet.set_dst_addr(LOCAL_MAC);
    ethernet.set_ethertype(EthernetProtocol::Ipv4);
    let mut ip = Ipv4Packet::new_unchecked(ethernet.payload_mut());
    ip.set_version(4);
    ip.set_header_len(20);
    ip.set_total_len((20 + range.len()) as u16);
    ip.set_ident(id);
    ip.set_hop_limit(64);
    ip.set_next_header(IpProtocol::Tcp);
    ip.set_src_addr(PEER_IP);
    ip.set_dst_addr(LOCAL_IP);
    ip.set_frag_offset(range.start as u16);
    ip.set_more_frags(more);
    ip.payload_mut().copy_from_slice(&segment[range]);
    ip.fill_checksum();
    let mut packet = pool.try_alloc().expect("Test pool exhausted");
    assert!(packet.copy_from_slice(&bytes));
    packet
}

fn mutate_ip(packet: &mut Mbuf, mutate: impl FnOnce(&mut Ipv4Packet<&mut [u8]>)) {
    let mut ip = Ipv4Packet::new_unchecked(&mut packet.data_mut()[14..]);
    mutate(&mut ip);
    ip.fill_checksum();
}

fn verify_frame(frame: &[u8], segment: &[u8]) {
    assert_eq!(frame.len(), 14 + 20 + segment.len());
    let ethernet = EthernetFrame::new_checked(frame).unwrap();
    assert_eq!(ethernet.src_addr(), PEER_MAC);
    assert_eq!(ethernet.dst_addr(), LOCAL_MAC);
    let ip = Ipv4Packet::new_checked(ethernet.payload()).unwrap();
    assert!(ip.verify_checksum(), "Normalized IPv4 checksum is invalid");
    assert!(!ip.more_frags());
    assert_eq!(ip.frag_offset(), 0);
    assert_eq!(ip.payload(), segment);
    let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
    assert!(tcp.verify_checksum(&PEER_IP.into(), &LOCAL_IP.into()));
}

fn assembles_large_and_tiny_fragments(pool: &Arc<MemPool>) {
    let available = pool.avail_count();
    let data = segment(4000);
    for (id, order) in [[0, 1, 2], [2, 1, 0], [1, 2, 0]].into_iter().enumerate() {
        let mut assembler = reassembler(pool, config());
        let ranges = [0..1480, 1480..2960, 2960..4000];
        for (position, index) in order.into_iter().enumerate() {
            let mut packet = fragment(pool, id as u16, &data, ranges[index].clone(), index != 2);
            if index != 0 {
                packet.data_mut()[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 9]);
            }
            let result = assembler.push(packet, 10).unwrap();
            if position == 2 {
                verify_frame(&result.unwrap(), &data);
            } else {
                assert!(result.is_none());
            }
        }
        assert_eq!(assembler.pending_datagrams(), 0);
        assert_eq!(assembler.retained_bytes(), 0);
        assert_eq!(assembler.stats().completed, 1);
        assert_eq!(pool.avail_count(), available);
    }

    let mut assembler = reassembler(pool, config());
    let count = Ipv4Reassembler::MAX_FRAGMENTS;
    let data = segment(count * 8);
    for index in (0..count).rev() {
        let result = assembler
            .push(
                fragment(
                    pool,
                    20,
                    &data,
                    index * 8..(index + 1) * 8,
                    index != count - 1,
                ),
                0,
            )
            .unwrap();
        if index == 0 {
            verify_frame(&result.unwrap(), &data);
        } else {
            assert!(result.is_none());
        }
    }
    assert_eq!(pool.avail_count(), available);
}

fn expires_without_refresh_and_reclaims_on_drop(pool: &Arc<MemPool>) {
    let available = pool.avail_count();
    let data = segment(48);
    let mut assembler = reassembler(pool, config());
    assert!(
        assembler
            .push(fragment(pool, 30, &data, 0..16, true), 10)
            .unwrap()
            .is_none()
    );
    assert!(
        assembler
            .push(fragment(pool, 30, &data, 16..32, true), 90)
            .unwrap()
            .is_none()
    );
    assert_eq!(assembler.expire(89), Err(Error::InvalidTimestamp));
    assert_eq!(assembler.expire(u64::MAX), Err(Error::InvalidTimestamp));
    assembler.expire(110).unwrap();
    assert_eq!(pool.avail_count(), available - 2);
    assembler.expire(111).unwrap();
    assert_eq!(assembler.stats().expired, 1);
    assert_eq!(assembler.pending_datagrams(), 0);
    assert_eq!(assembler.retained_bytes(), 0);
    assert_eq!(pool.avail_count(), available);

    assembler
        .push(fragment(pool, 30, &data, 0..16, true), 112)
        .unwrap();
    let result = assembler
        .push(fragment(pool, 30, &data, 16..48, false), 112)
        .unwrap()
        .unwrap();
    verify_frame(&result, &data);
    assembler
        .push(fragment(pool, 31, &data, 0..16, true), 113)
        .unwrap();
    assert_eq!(pool.avail_count(), available - 1);
    drop(assembler);
    assert_eq!(pool.avail_count(), available);
}

fn rejects_conflicting_assemblies_until_expiry(pool: &Arc<MemPool>) {
    let available = pool.avail_count();
    let data = segment(48);
    for conflicting in [0..24, 16..32] {
        let mut assembler = reassembler(pool, config());
        assembler
            .push(fragment(pool, 40, &data, 0..24, true), 0)
            .unwrap();
        assert_eq!(
            assembler.push(fragment(pool, 40, &data, conflicting, true), 1),
            Err(Error::ConflictingFragments)
        );
        assert_eq!(
            assembler.push(fragment(pool, 40, &data, 24..48, false), 90),
            Err(Error::ConflictingFragments)
        );
        assembler.expire(101).unwrap();
        assert_eq!(pool.avail_count(), available);
        assembler
            .push(fragment(pool, 40, &data, 0..24, true), 102)
            .unwrap();
        verify_frame(
            &assembler
                .push(fragment(pool, 40, &data, 24..48, false), 102)
                .unwrap()
                .unwrap(),
            &data,
        );
    }

    let mut assembler = reassembler(pool, config());
    assembler
        .push(fragment(pool, 41, &data, 32..48, false), 0)
        .unwrap();
    assert_eq!(
        assembler.push(fragment(pool, 41, &data, 16..32, false), 1),
        Err(Error::ConflictingFragments)
    );
    drop(assembler);
    assert_eq!(pool.avail_count(), available);
}

fn enforces_admission_limits(pool: &Arc<MemPool>) {
    let available = pool.avail_count();
    let data = segment(48);
    let mut limits = config();
    limits.max_fragments = Ipv4Reassembler::MAX_FRAGMENTS + 1;
    assert!(matches!(
        Ipv4Reassembler::new(pool.clone(), LOCAL_MAC, LOCAL_IP, limits),
        Err(dpdk_net::api::Errno::EINVAL)
    ));
    limits = config();
    limits.max_datagrams = 1;
    limits.max_fragments = 2;
    let mut assembler = reassembler(pool, limits);
    assembler
        .push(fragment(pool, 50, &data, 0..16, true), 0)
        .unwrap();
    let charge = assembler.retained_bytes();
    assert_eq!(
        assembler.push(fragment(pool, 51, &data, 0..16, true), 0),
        Err(Error::DatagramLimit)
    );
    assembler
        .push(fragment(pool, 50, &data, 16..32, true), 0)
        .unwrap();
    assert_eq!(
        assembler.push(fragment(pool, 50, &data, 32..48, false), 0),
        Err(Error::FragmentLimit)
    );
    drop(assembler);
    assert_eq!(pool.avail_count(), available);

    limits = config();
    limits.max_retained_bytes = charge;
    let mut assembler = reassembler(pool, limits);
    assembler
        .push(fragment(pool, 52, &data, 0..16, true), 0)
        .unwrap();
    assert_eq!(assembler.retained_bytes(), charge);
    assert_eq!(
        assembler.push(fragment(pool, 52, &data, 16..48, false), 0),
        Err(Error::ByteLimit)
    );
    drop(assembler);
    assert_eq!(pool.avail_count(), available);

    limits = config();
    limits.max_packet_len = 60;
    let mut assembler = reassembler(pool, limits);
    assert_eq!(
        assembler.push(fragment(pool, 53, &data, 32..48, false), 0),
        Err(Error::InvalidFragment)
    );
    let data = segment(40);
    assembler
        .push(fragment(pool, 53, &data, 0..24, true), 0)
        .unwrap();
    verify_frame(
        &assembler
            .push(fragment(pool, 53, &data, 24..40, false), 0)
            .unwrap()
            .unwrap(),
        &data,
    );
    assert_eq!(pool.avail_count(), available);

    limits = config();
    limits.reserve_mbufs = available - 1;
    let mut assembler = reassembler(pool, limits);
    assembler
        .push(fragment(pool, 54, &data, 0..24, true), 0)
        .unwrap();
    assert_eq!(
        assembler.push(fragment(pool, 54, &data, 24..40, false), 0),
        Err(Error::PoolReserve)
    );
    drop(assembler);
    assert_eq!(pool.avail_count(), available);
}

fn rejects_invalid_input_without_retaining_it(pool: &Arc<MemPool>) {
    let available = pool.avail_count();
    let data = segment(48);
    let mut assembler = reassembler(pool, config());
    let mut bad_checksum = fragment(pool, 60, &data, 0..16, true);
    bad_checksum.data_mut()[24] ^= 1;
    assert_eq!(assembler.push(bad_checksum, 0), Err(Error::InvalidFragment));
    for mutate in [
        |ip: &mut Ipv4Packet<&mut [u8]>| ip.set_dont_frag(true),
        |ip: &mut Ipv4Packet<&mut [u8]>| ip.set_version(6),
    ] {
        let mut packet = fragment(pool, 60, &data, 0..16, true);
        mutate_ip(&mut packet, mutate);
        assert_eq!(assembler.push(packet, 0), Err(Error::InvalidFragment));
    }
    let mut packet = fragment(pool, 60, &data, 0..16, true);
    mutate_ip(&mut packet, |ip| ip.set_next_header(IpProtocol::Udp));
    assert_eq!(assembler.push(packet, 0), Err(Error::UnsupportedFragment));
    let mut packet = fragment(pool, 60, &data, 0..16, true);
    mutate_ip(&mut packet, |ip| ip.set_header_len(24));
    assert_eq!(assembler.push(packet, 0), Err(Error::UnsupportedFragment));
    let mut packet = fragment(pool, 60, &data, 0..16, true);
    mutate_ip(&mut packet, |ip| {
        ip.set_dst_addr(Ipv4Address::new(10, 81, 0, 99));
    });
    assert_eq!(assembler.push(packet, 0), Err(Error::WrongDestination));
    assert_eq!(
        assembler.push(fragment(pool, 60, &data, 0..15, true), 0),
        Err(Error::InvalidFragment)
    );
    assert_eq!(
        assembler.push(fragment(pool, 60, &data, 0..0, true), 0),
        Err(Error::InvalidFragment)
    );
    assert_eq!(
        assembler.push(fragment(pool, 60, &data, 0..48, false), 0),
        Err(Error::UnsupportedFragment)
    );
    let mut packet = fragment(pool, 60, &data, 0..32, true);
    assert!(packet.trim(1));
    assert_eq!(assembler.push(packet, 0), Err(Error::InvalidFragment));
    assert_eq!(assembler.pending_datagrams(), 0);
    assert_eq!(pool.avail_count(), available);

    let foreign = MemPool::create(
        format!("frag_other_{}", std::process::id()),
        &MemPoolConfig::new()
            .num_mbufs(7)
            .cache_size(0)
            .data_room_size(2176),
    )
    .unwrap();
    let foreign_available = foreign.avail_count();
    assert_eq!(
        assembler.push(fragment(&foreign, 60, &data, 0..16, true), 0),
        Err(Error::InvalidBuffer)
    );
    assert_eq!(foreign.avail_count(), foreign_available);

    let mut data = data;
    data[12] = 0;
    assembler
        .push(fragment(pool, 61, &data, 0..16, true), 0)
        .unwrap();
    assert_eq!(
        assembler.push(fragment(pool, 61, &data, 16..48, false), 0),
        Err(Error::InvalidFragment)
    );
    assert_eq!(assembler.pending_datagrams(), 0);
    assert_eq!(pool.avail_count(), available);
}

fn expiry_drains_more_than_one_native_death_row(pool: &Arc<MemPool>) {
    let available = pool.avail_count();
    let mut limits = config();
    limits.max_datagrams = 64;
    let mut assembler = reassembler(pool, limits);
    let data = segment(Ipv4Reassembler::MAX_FRAGMENTS * 8);
    for id in 100..164 {
        for index in 0..Ipv4Reassembler::MAX_FRAGMENTS - 1 {
            assert!(
                assembler
                    .push(
                        fragment(pool, id, &data, index * 8..(index + 1) * 8, true),
                        0,
                    )
                    .unwrap()
                    .is_none()
            );
        }
    }
    let death_row: ffi::rte_ip_frag_death_row = unsafe { std::mem::zeroed() };
    assert!(
        (available - pool.avail_count()) as usize > death_row.row.len(),
        "Fixture did not exceed native deferred-free capacity"
    );
    assembler.expire(101).unwrap();
    assert_eq!(assembler.pending_datagrams(), 0);
    assert_eq!(assembler.retained_bytes(), 0);
    assert_eq!(pool.avail_count(), available);
}

#[test]
fn bounded_ipv4_tcp_reassembly() -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(20))?;
    let name = format!("frag_{}", std::process::id());
    let _eal = init_eal(&name, 1)?;
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(1023)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    assembles_large_and_tiny_fragments(&pool);
    expires_without_refresh_and_reclaims_on_drop(&pool);
    rejects_conflicting_assemblies_until_expiry(&pool);
    enforces_admission_limits(&pool);
    rejects_invalid_input_without_retaining_it(&pool);
    expiry_drains_more_than_one_native_death_row(&pool);
    Ok(())
}
