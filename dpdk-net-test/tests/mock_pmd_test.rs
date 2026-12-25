use dpdk_net::api::Errno;
use dpdk_net::api::rte::eth::{EthDev, iter_all_ports, iter_ports, rss_hf};
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::DpdkDevice;
use dpdk_net::runtime::{
    Reactor, RssProfile, TcpPortRegistry, TcpRssPolicy, UdpPortRegistry, UdpRssPolicy,
};
use dpdk_net::socket::{ConnectError, TcpStream, UdpSocket};
use dpdk_net_sys::ffi;
use dpdk_net_test::eal::init_eal;
use dpdk_net_test::mock::{Packet, RingPort};
use dpdk_net_util::{DeviceProfile, DpdkApp, PollMode};
use smoltcp::iface::{Config, Interface};
use smoltcp::wire::{EthernetAddress, IpCidr, IpEndpoint, Ipv4Address};
use std::ffi::CStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const LOCAL: Ipv4Address = Ipv4Address::new(10, 0, 0, 2);
const PEER: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);

fn stale_port_cannot_control_replacement(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut old = RingPort::new("old", 1, 8, pool, None)?;
    let id = old.dev.port_id();
    DpdkApp::new()
        .eth_dev(id)
        .ip(LOCAL)
        .gateway(PEER)
        .mbufs_per_queue(1024)
        .descriptors(128, 128)
        .run(|_| async {});
    let mut replacement = RingPort::new("next", 1, 8, pool, None)?;
    assert_eq!(replacement.dev.port_id(), id);
    assert!(old.start(pool).is_err());
    assert_eq!(replacement.dev.info()?.nb_rx_queues, 0);
    old.close()?;

    // Even a fixture which started its own port can lose it to external close.
    replacement.start(pool)?;
    replacement.dev.stop()?;
    replacement.dev.close()?;
    let mut live = RingPort::new("live", 1, 8, pool, None)?;
    assert_eq!(live.dev.port_id(), id);
    live.start(pool)?;
    replacement.close()?;
    live.rx[0]
        .enqueue(Packet::new(pool, b"still running")?)
        .map_err(|_| "RX full")?;
    assert_eq!(RxQueue::new(id, 0).rx_burst::<1>().len(), 1);
    live.close()
}

fn separate_interrupt_source(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut gap = RingPort::new("gap", 1, 8, pool, None)?;
    let mut data = RingPort::new("data", 1, 8, pool, None)?;
    let mut source = RingPort::new("source", 1, 8, pool, None)?;
    gap.close()?;
    let ids = [data.dev.port_id(), source.dev.port_id()];
    assert_eq!(iter_ports().collect::<Vec<_>>(), ids);
    assert_eq!(iter_all_ports().collect::<Vec<_>>(), ids);

    // Only the notification port has a vector. Registering on the data port
    // instead would fail, even though the queue counts agree.
    data.start(pool)?;
    source.start_with_interrupts(pool)?;
    // SAFETY: One queue on each fixture, exclusively held until the guards drop.
    unsafe {
        let profile = DeviceProfile::new(ids[0]).with_rx_interrupt_source(ids[1]);
        for mode in [
            PollMode::Interrupt,
            PollMode::Adaptive {
                idle_poll_threshold: 8.try_into()?,
            },
        ] {
            let registrations = profile.register_interrupts(mode)?.unwrap();
            assert_eq!(registrations.len(), 1);
        }
        let busy = profile.with_validator(|_, _| panic!("busy polling queried RX interrupts"));
        assert!(busy.register_interrupts(PollMode::Busy)?.is_none());
    }
    source.close()?;
    data.close()
}

fn clients_use_effective_reta(port: &RingPort, pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let id = port.dev.port_id();
    let mut device = DpdkDevice::new(
        RxQueue::new(id, 1),
        TxQueue::new(id, 1),
        pool.clone(),
        1500,
        2048,
    );
    let mac = EthernetAddress(port.dev.mac_addr()?.addr_bytes);
    let mut iface = Interface::new(
        Config::new(mac.into()),
        &mut device,
        std::time::Instant::now().into(),
    );
    iface.update_ip_addrs(|addrs| addrs.push(IpCidr::new(LOCAL.into(), 24)).unwrap());
    assert!(matches!(
        TcpRssPolicy::query(id, LOCAL, 2, RssProfile::new(c"wrong_driver")),
        Err(Errno::EOPNOTSUPP)
    ));
    let qualified = Arc::new(AtomicBool::new(false));
    let profile = || {
        let qualified = qualified.clone();
        RssProfile::new(c"net_mock").with_validator(move |rss| {
            assert_eq!(rss.port, id);
            assert_eq!(&rss.reta[..4], &[1, 1, 0, 1]);
            if !qualified.load(Ordering::Acquire) {
                return Err(Errno::EIO);
            }
            Ok(())
        })
    };
    assert!(matches!(
        TcpRssPolicy::query(id, LOCAL, 2, profile()),
        Err(Errno::EIO)
    ));
    qualified.store(true, Ordering::Release);
    let reactor = Reactor::new_with_tcp_ports(device, iface, TcpPortRegistry::new(id, LOCAL, 2)?)?
        .with_tcp_rss(TcpRssPolicy::query(id, LOCAL, 2, profile())?)?
        .with_udp_ports(UdpPortRegistry::new(id, LOCAL, 2)?)?
        .with_udp_rss(UdpRssPolicy::query(
            id,
            LOCAL,
            2,
            RssProfile::new(c"net_mock"),
        )?)?;
    let handle = reactor.handle();
    // Every tuple hashes to zero, but RETA[0] points to queue one. A policy
    // using hash % queues would reject both active opens on this reactor.
    let _tcp = TcpStream::connect(&handle, PEER.into(), 8080, 50000, 64, 64)?;
    qualified.store(false, Ordering::Release);
    let connect = || TcpStream::connect(&handle, PEER.into(), 8080, 50001, 64, 64);
    assert!(matches!(connect(), Err(ConnectError::Device(Errno::EIO))));
    qualified.store(true, Ordering::Release);
    assert!(matches!(connect(), Err(ConnectError::RssChanged)));
    let _udp = UdpSocket::connect(&handle, IpEndpoint::new(PEER.into(), 9000), 1, 1, 64)?;
    handle.abort_sockets();
    Ok(())
}

#[test]
fn mock_driver_dispatches_ethdev_calls() -> dpdk_net::Result<()> {
    let name = format!("mock_{}", std::process::id());
    let _eal = init_eal(&name, 1)?;
    let pool = Arc::new(MemPool::create(
        name.as_str(),
        &MemPoolConfig::new()
            .num_mbufs(127)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let before = EthDev::count_avail();
    stale_port_cannot_control_replacement(&pool)?;
    separate_interrupt_source(&pool)?;
    assert_eq!(EthDev::count_avail(), before);
    for _ in 0..2 {
        let mut port = RingPort::new(&name, 2, 8, &pool, None)?;
        assert!(RingPort::new(&name, 2, 8, &pool, None).is_err());
        assert_eq!(EthDev::count_avail(), before + 1);
        let info = port.dev.info()?;
        assert!(!info.driver_name.is_null());
        assert_eq!(unsafe { CStr::from_ptr(info.driver_name) }, c"net_mock");
        assert_eq!((info.max_rx_queues, info.max_tx_queues), (2, 2));
        port.start_with_interrupts(&pool)?;
        let id = port.dev.port_id();
        let fd = unsafe { ffi::rte_eth_dev_rx_intr_ctl_q_get_fd(id, 0) };
        assert!(fd >= 0);
        // A zero key hashes every tuple to slot zero. Change only this slot;
        // the remaining round-robin entries must survive the masked update.
        let flags = rss_hf::NONFRAG_IPV4_TCP | rss_hf::NONFRAG_IPV4_UDP;
        port.dev.update_rss_hash(flags, Some(&[0; 40]))?;
        assert_eq!(port.dev.rss_hash_conf()?, (flags, vec![0; 40]));
        let mut reta = ffi::rte_eth_rss_reta_entry64 {
            mask: 1,
            reta: [0; 64],
        };
        reta.reta[0] = 1;
        assert_eq!(
            unsafe { ffi::rte_eth_dev_rss_reta_update(id, &mut reta, 64) },
            0
        );
        assert_eq!(&port.dev.query_rss_reta()?[..4], &[1, 1, 0, 1]);
        clients_use_effective_reta(&port, &pool)?;
        let mut frame = [0u8; 60];
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        frame[14] = 0x45;
        frame[16..18].copy_from_slice(&28u16.to_be_bytes());
        frame[23] = 17;
        frame[26..30].copy_from_slice(&[10, 0, 0, 1]);
        frame[34..40].copy_from_slice(&[1, 2, 3, 4, 0, 8]);
        for (fragment, expected) in [(false, 1), (true, 0)] {
            frame[20] = if fragment { 0x20 } else { 0 };
            let queue = port
                .inject(Packet::new(&pool, &frame)?)
                .map_err(|_| "RX ring full")?;
            assert_eq!(queue, expected);
            assert!(port.rx[usize::from(expected)].dequeue().is_some());
        }
        port.close()?;
        assert_eq!(unsafe { nix::libc::fcntl(fd, nix::libc::F_GETFD) }, -1);
        assert_eq!(nix::errno::Errno::last(), nix::errno::Errno::EBADF);
        assert_eq!(EthDev::count_avail(), before);
    }
    Ok(())
}
