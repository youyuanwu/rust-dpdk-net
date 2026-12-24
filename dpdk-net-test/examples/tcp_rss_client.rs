//! Isolated two-worker virtio RSS qualification; never use a management NIC.

use dpdk_net::api::rte::eal::EalBuilder;
use dpdk_net::api::rte::eth::{EthDev, rss_hf};
use dpdk_net::socket::{ConnectError, TcpStream};
use dpdk_net_util::{DpdkApp, RssProfile};
use smoltcp::wire::Ipv4Address;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

async fn echo(stream: &TcpStream, owner: u16, client: u8, chunks: usize) {
    for chunk in 0..chunks {
        let request: Vec<_> = (0..4096)
            .map(|offset| {
                (offset as u8)
                    .wrapping_add(owner as u8)
                    .wrapping_add(client)
                    .wrapping_add(chunk as u8)
            })
            .collect();
        let mut sent = 0;
        while sent < request.len() {
            let count = stream
                .send(&request[sent..])
                .await
                .expect("TCP send failed");
            assert_ne!(count, 0);
            sent += count;
        }
        let mut response = vec![0; request.len()];
        let mut received = 0;
        while received < response.len() {
            let count = stream
                .recv(&mut response[received..])
                .await
                .expect("TCP receive failed");
            assert_ne!(count, 0, "Incomplete echo");
            received += count;
        }
        assert_eq!(response, request);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !(2..=3).contains(&args.len()) || args.get(2).is_some_and(|arg| arg != "fault") {
        return Err("Usage: tcp_rss_client <dedicated PCI address> <peer IPv4> [fault]".into());
    }
    let peer: Ipv4Address = args[1].parse()?;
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
        .file_prefix(format!("rss_{}", std::process::id()));
    if let Some(driver) = std::env::var_os("DPDK_DRIVER_PATH") {
        eal = eal.arg("-d").arg(
            driver
                .into_string()
                .map_err(|_| "DPDK_DRIVER_PATH must be UTF-8")?,
        );
    }
    let _eal = eal.init()?;
    let ready = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicUsize::new(0));
    let progress = Arc::new(AtomicUsize::new(0));
    let confirmed = Arc::new(AtomicBool::new(false));
    let result_flag = confirmed.clone();
    let result = std::panic::catch_unwind(move || {
        DpdkApp::new()
            .eth_dev(0)
            .ip(Ipv4Address::new(10, 0, 1, 4))
            .gateway(Ipv4Address::new(10, 0, 1, 6))
            .mbufs_per_queue(1024)
            .tcp_active_open_rss(RssProfile::new(c"net_virtio"))
            .run(move |ctx| {
                let ready = ready.clone();
                let entered = entered.clone();
                let progress = progress.clone();
                let confirmed = confirmed.clone();
                async move {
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
                        let held =
                            TcpStream::connect(&ctx.reactor, peer.into(), 8080, 0, 4096, 4096)
                                .unwrap();
                        held.wait_connected()
                            .await
                            .expect("Fault-case handshake failed");
                        echo(&held, ctx.queue_id, 0, 1).await;
                        progress.fetch_add(1, Ordering::AcqRel);
                        while progress.load(Ordering::Acquire) != 2 {
                            tokio::task::yield_now().await;
                        }
                        if ctx.queue_id == 0 {
                            let device = EthDev::new(0);
                            let (_, mut key) = device.rss_hash_conf().unwrap();
                            key[0] ^= 1;
                            device
                                .update_rss_hash(rss_hf::NONFRAG_IPV4_TCP, Some(&key))
                                .unwrap();
                            assert!(matches!(
                                TcpStream::connect(
                                    &ctx.reactor,
                                    peer.into(),
                                    8080,
                                    0,
                                    usize::MAX,
                                    usize::MAX
                                ),
                                Err(ConnectError::RssChanged)
                            ));
                            confirmed.store(true, Ordering::Release);
                            println!("RSS changed rejected before SYN: RssChanged");
                        } else {
                            std::future::pending::<()>().await;
                        }
                        return;
                    }
                    drop(
                        TcpStream::connect(&ctx.reactor, peer.into(), 8080, 0, 4096, 4096).unwrap(),
                    );
                    let mut tasks = tokio::task::JoinSet::new();
                    for index in 0..4 {
                        let stream =
                            TcpStream::connect(&ctx.reactor, peer.into(), 8080, 0, 4096, 4096)
                                .unwrap();
                        let owner = ctx.queue_id;
                        tasks.spawn_local(async move {
                            stream.wait_connected().await.expect("Handshake failed");
                            echo(&stream, owner, index, 256).await;
                            stream.close().await.expect("TCP close failed");
                        });
                    }
                    while let Some(result) = tasks.join_next().await {
                        result.expect("Echo task failed");
                    }
                }
            });
    });
    match result {
        Ok(()) if !fault => {
            println!("RSS active-open qualification passed: workers=2 clients=8 bytes=8388608")
        }
        Err(payload) => {
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied());
            if fault
                && result_flag.load(Ordering::Acquire)
                && message.is_some_and(|message| {
                    message.contains("DPDK application failed")
                        && (message.contains("closed TCP group admission")
                            || message.contains("cancelled after group failure"))
                })
            {
                println!("RSS readback-change admission gate passed");
            } else {
                std::panic::resume_unwind(payload);
            }
        }
        Ok(()) => return Err("RSS fault unexpectedly completed without closing the group".into()),
    }
    Ok(())
}
