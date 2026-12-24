//! Isolated fixed-peer UDP RSS qualification; never use a management NIC.

use dpdk_net::api::rte::eal::EalBuilder;
use dpdk_net::api::rte::eth::EthDev;
use dpdk_net::socket::{MAX_UDP_DATAGRAM_SIZE, UdpSocket};
use dpdk_net_util::{DpdkApp, RssProfile};
use smoltcp::wire::{IpEndpoint, Ipv4Address};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const ROUNDS: usize = (1024 * 1024usize).div_ceil(MAX_UDP_DATAGRAM_SIZE);

async fn echo(socket: &UdpSocket, owner: u16, client: u8, rounds: usize) -> usize {
    let mut bytes = 0;
    let mut response = [0; MAX_UDP_DATAGRAM_SIZE];
    for round in 0..rounds {
        let length = match round {
            0 => 0,
            1 => 1,
            2 => 7,
            _ => MAX_UDP_DATAGRAM_SIZE,
        };
        let request: Vec<_> = (0..length)
            .map(|offset| {
                (offset as u8)
                    .wrapping_add(owner as u8)
                    .wrapping_add(client)
                    .wrapping_add(round as u8)
            })
            .collect();
        assert_eq!(
            socket.send(&request).await.expect("UDP send failed"),
            length
        );
        assert_eq!(
            socket.recv(&mut response).await.expect("UDP echo failed"),
            length
        );
        assert_eq!(&response[..length], request);
        bytes += length;
    }
    bytes
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !(2..=3).contains(&args.len()) || args.get(2).is_some_and(|arg| arg != "fault") {
        return Err("Usage: udp_rss_client <dedicated PCI address> <peer IPv4> [fault]".into());
    }
    let peer = IpEndpoint::new(args[1].parse::<Ipv4Address>()?.into(), 9000);
    let fault = args.len() == 3;
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_target(false)
        .with_env_filter(
            "dpdk_net::device::dpdk_device=trace,dpdk_net_util::app=info,dpdk_net::runtime=error",
        )
        .init();
    let mut eal = EalBuilder::new()
        .core_list("0,1")
        .allow(&args[0])
        .arg("--socket-mem=64")
        .arg("--no-telemetry")
        .file_prefix(format!("udp_rss_{}", std::process::id()));
    if let Some(driver) = std::env::var_os("DPDK_DRIVER_PATH") {
        eal = eal.arg("-d").arg(
            driver
                .into_string()
                .map_err(|_| "DPDK_DRIVER_PATH must be UTF-8")?,
        );
    }
    let _eal = eal.init()?;
    let entered = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicUsize::new(0));
    let confirmed = Arc::new(AtomicBool::new(false));
    let report = confirmed.clone();
    let result = std::panic::catch_unwind(move || {
        DpdkApp::new()
            .eth_dev(0)
            .ip(Ipv4Address::new(10, 0, 1, 4))
            .gateway(Ipv4Address::new(10, 0, 1, 6))
            .mbufs_per_queue(1024)
            .tcp_active_open_rss(RssProfile::new(c"net_virtio"))
            .udp_client_rss(RssProfile::new(c"net_virtio"))
            .run(move |ctx| {
                let entered = entered.clone();
                let ready = ready.clone();
                let progress = progress.clone();
                let confirmed = confirmed.clone();
                async move {
                    let sockets: Vec<_> = (0..if fault { 1 } else { 4 })
                        .map(|_| {
                            UdpSocket::connect(&ctx.reactor, peer, 8, 8, MAX_UDP_DATAGRAM_SIZE)
                                .expect("UDP client allocation failed")
                        })
                        .collect();
                    entered.fetch_add(1, Ordering::AcqRel);
                    if ctx.queue_id == 0 {
                        while entered.load(Ordering::Acquire) != 2 {
                            tokio::task::yield_now().await;
                        }
                        let device = EthDev::new(0);
                        let (flags, key) = device.rss_hash_conf().expect("RSS key read failed");
                        let reta = device.query_rss_reta().expect("RETA read failed");
                        let key: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
                        println!("RSS key={key} flags={flags} reta={reta:?}");
                        ready.store(true, Ordering::Release);
                    }
                    while !ready.load(Ordering::Acquire) {
                        tokio::task::yield_now().await;
                    }
                    if fault {
                        echo(&sockets[0], ctx.queue_id, 0, 4).await;
                        progress.fetch_add(1, Ordering::AcqRel);
                        while progress.load(Ordering::Acquire) != 2 {
                            tokio::task::yield_now().await;
                        }
                        if ctx.queue_id == 0 {
                            let device = EthDev::new(0);
                            let (flags, mut key) = device.rss_hash_conf().unwrap();
                            key[0] ^= 1;
                            device.update_rss_hash(flags, Some(&key)).unwrap();
                            let error = UdpSocket::connect(
                                &ctx.reactor,
                                peer,
                                usize::MAX,
                                usize::MAX,
                                usize::MAX,
                            )
                            .err()
                            .expect("Changed RSS was accepted");
                            assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
                            assert!(error.to_string().contains("UDP RSS configuration changed"));
                            confirmed.store(true, Ordering::Release);
                            println!("UDP RSS changed rejected before datagram");
                        } else {
                            std::future::pending::<()>().await;
                        }
                        return;
                    }
                    let mut tasks = tokio::task::JoinSet::new();
                    for (index, socket) in sockets.into_iter().enumerate() {
                        let owner = ctx.queue_id;
                        tasks.spawn_local(async move {
                            let bytes = echo(&socket, owner, index as u8, ROUNDS + 3).await;
                            println!(
                                "UDP client queue={owner} port={} bytes={bytes} datagrams={}",
                                socket.endpoint().port,
                                ROUNDS + 3
                            );
                            socket.close();
                        });
                    }
                    while let Some(result) = tasks.join_next().await {
                        result.expect("UDP echo task failed");
                    }
                }
            });
    });
    match result {
        Ok(()) if !fault => println!("UDP RSS qualification passed: workers=2 clients=8"),
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied());
            if fault
                && report.load(Ordering::Acquire)
                && message.is_some_and(|message| {
                    message.contains("DPDK application failed")
                        && (message.contains("closed UDP group admission")
                            || message.contains("cancelled after group failure"))
                })
            {
                println!("UDP RSS readback-change admission gate passed");
            } else {
                std::panic::resume_unwind(payload);
            }
        }
        Ok(()) => return Err("UDP RSS fault did not close the group".into()),
    }
    Ok(())
}
