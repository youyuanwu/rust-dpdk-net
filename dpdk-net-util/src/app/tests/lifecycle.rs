use super::*;
use crate::app::coordination::Coordination;
use std::sync::{Mutex, mpsc};

pub(super) fn peer_exit_cancels_workers(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let _watchdog = Watchdog::new(Duration::from_secs(10))?;
    let before = EthDev::count_avail();
    for panic in [false, true] {
        let port = RingPort::new("peer_exit", 2, 128, pool, None)?;
        let app = DpdkApp::new()
            .eth_dev(port.dev.port_id())
            .ip(SERVER)
            .gateway(PEER)
            .mbufs_per_queue(1024)
            .descriptors(128, 128)
            .poll_mode(PollMode::Interrupt);
        let (ready, started) = mpsc::channel();
        let result = std::panic::catch_unwind(move || {
            with_peer(
                app,
                move |_| {
                    for _ in 0..2 {
                        started.recv_timeout(Duration::from_secs(2))?;
                    }
                    if panic {
                        panic!("Injected peer panic");
                    }
                    Err("Injected peer error".into())
                },
                move |_| {
                    ready.send(()).unwrap();
                    std::future::pending()
                },
            )
        });
        if panic {
            assert_eq!(
                result.unwrap_err().downcast_ref::<&str>(),
                Some(&"Injected peer panic")
            );
        } else {
            assert_eq!(
                result.unwrap().unwrap_err().to_string(),
                "Injected peer error"
            );
        }
        assert_eq!(EthDev::count_avail(), before);
        assert!(Lcore::workers().all(|core| core.is_available()));
    }
    Ok(())
}

pub(super) fn reject_unregistered_caller() {
    let panic = std::thread::spawn(|| {
        assert!(Lcore::current().is_none());
        DpdkApp::new()
            .eth_dev(u16::MAX)
            .ip(SERVER)
            .gateway(PEER)
            .run(|_| async {});
    })
    .join()
    .unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"DpdkApp::run must be called on the EAL main lcore")
    );
}

pub(super) fn unlaunched_runner_closes_device(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let before = EthDev::count_avail();
    let name = format!("unrun_{}", std::process::id());
    let mut port = RingPort::new(&name, 2, 128, pool, None)?;
    let app = DpdkApp::new()
        .eth_dev(port.dev.port_id())
        .ip(SERVER)
        .gateway(PEER)
        .mbufs_per_queue(1024)
        .descriptors(128, 128);
    let runner = AppRunner::new(app)?;
    assert_eq!(EthDev::count_avail(), before + 1);
    drop(runner);
    assert_eq!(EthDev::count_avail(), before, "Unlaunched port still open");
    port.close()
}

pub(super) fn reject_unrelated_interrupt_port(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    let mut source = RingPort::new("rx_source", 2, 128, pool, None)?;
    source.start_with_interrupts(pool)?;
    let before = EthDev::count_avail();
    let mut data = RingPort::new("rx_data", 2, 128, pool, None)?;
    // SAFETY: Both fixture ports have two exclusive interrupt queues and
    // remain live through registration and teardown.
    let profile = unsafe {
        DeviceProfile::new(data.dev.port_id()).with_rx_interrupt_source(source.dev.port_id())
    };
    let app = DpdkApp::new()
        .eth_dev(profile.with_validator(|data, source| {
            if data.mac_addr()?.addr_bytes != source.mac_addr()?.addr_bytes {
                return Err("Unrelated notification source".into());
            }
            Ok(())
        }))
        .ip(SERVER)
        .gateway(PEER)
        .mbufs_per_queue(1024)
        .descriptors(128, 128)
        .poll_mode(PollMode::Interrupt);
    let Err(error) = AppRunner::new(app) else {
        panic!("Unrelated RX interrupt port accepted");
    };
    assert_eq!(error.to_string(), "Unrelated notification source");
    assert_eq!(EthDev::count_avail(), before);
    data.close()?;
    source.close()
}

pub(super) fn callback_drop_closes_device(pool: &Arc<MemPool>) -> dpdk_net::Result<()> {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("Injected callback destructor failure");
        }
    }

    let before = EthDev::count_avail();
    let name = format!("drop_{}", std::process::id());
    let mut port = RingPort::new(&name, 2, 128, pool, None)?;
    let id = port.dev.port_id();
    let panic = std::panic::catch_unwind(|| {
        let guard = PanicOnDrop;
        DpdkApp::new()
            .eth_dev(id)
            .ip(SERVER)
            .gateway(PEER)
            .mbufs_per_queue(1024)
            .descriptors(128, 128)
            .run(move |_| {
                let _keep_alive = &guard;
                async {}
            });
    })
    .unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>(),
        Some(&"Injected callback destructor failure")
    );
    assert_eq!(
        EthDev::count_avail(),
        before,
        "Device still open after unwind"
    );
    port.close()
}

pub(super) fn cancel_before_runtime_drop(
    port: &RingPort,
    pool: &Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<()> {
    let setup = prepare_software_model(port, pool.clone(), rss)?;
    let (tx, rx) = mpsc::channel::<()>();
    let endpoints = Mutex::new((Some(tx), Some(rx)));
    let ready = Arc::new(tokio::sync::Barrier::new(2));
    let released = Arc::new(AtomicBool::new(false));
    let report = released.clone();
    let result = run_workers(setup, move |ctx| {
        let ready = ready.clone();
        let released = released.clone();
        let (tx, rx) = {
            let mut ends = endpoints.lock().unwrap();
            if ctx.queue_id == 0 {
                (None, ends.1.take())
            } else {
                (ends.0.take(), None)
            }
        };
        async move {
            ready.wait().await;
            if let Some(rx) = rx {
                tokio::task::spawn_blocking(move || {
                    let result = rx.recv_timeout(Duration::from_secs(2));
                    released.store(
                        matches!(result, Err(mpsc::RecvTimeoutError::Disconnected)),
                        Ordering::Release,
                    );
                });
                ctx.reactor.abort_sockets();
            }
            // Only cancellation of the peer callback releases the blocking task.
            let _sender = tx;
            std::future::pending::<()>().await;
        }
    });
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Socket group closed unexpectedly")
    );
    assert!(
        report.load(Ordering::Acquire),
        "Runtime drop waited for an uncancelled peer"
    );
    Ok(())
}

pub(super) fn late_reply_during_drain(
    port: &RingPort,
    pool: &Arc<MemPool>,
    rss: Arc<Ipv4TcpRss>,
) -> dpdk_net::Result<()> {
    let available = pool.avail_count();
    let setup = prepare_software_model(port, pool.clone(), rss)?;
    let mut request = dpdk_net_test::util::build_arp_reply(
        setup.mac.0,
        SERVER.octets(),
        [2, 0, 0, 0, 0, 2],
        PEER.octets(),
    );
    request[21] = 1; // ARP request
    let (network, mut workers) = setup.prepare()?;
    let coordination = Coordination::new(workers.len());
    let worker = workers.remove(0);
    let mut reactor = network.create_reactor(worker.queue, worker.arp, worker.fragments);
    let handle = reactor.handle();
    let ctx = WorkerContext {
        queue_id: worker.queue,
        lcore: worker.lcore,
        socket_id: worker.lcore.socket_id(),
        reactor: handle.clone(),
    };
    while port.tx[0].enqueue(Packet::new(pool, &[0; 60])?).is_ok() {}
    Builder::new_current_thread().build()?.block_on(async {
        tokio::try_join!(coordination.ready(), coordination.ready())?;
        let callback = |_| async {};
        tokio::try_join!(
            worker::run_application(&coordination, ctx, &callback),
            async {
                coordination.application_finished().await?;
                while !handle.is_shutdown() {
                    tokio::task::yield_now().await;
                }
                // The early worker has already reported its TX batch drained.
                port.rx[0]
                    .enqueue(Packet::new(pool, &request)?)
                    .map_err(|_| "Late ARP RX ring full")?;
                reactor.poll_turn(Instant::from(WallInstant::now()));
                assert!(
                    handle.cleanup_pending(),
                    "TX backpressure did not retain the late reply"
                );
                assert!(!coordination.drained(), "A peer is still draining");
                coordination.worker_drained().await?;
                assert!(
                    coordination.drained(),
                    "Teardown must see the completed barrier"
                );
                Ok::<_, dpdk_net::BoxError>(())
            }
        )?;
        Ok::<_, dpdk_net::BoxError>(())
    })?;
    drop(reactor);
    while port.tx[0].dequeue().is_some() {}
    assert!(!handle.cleanup_pending());
    assert_eq!(
        pool.avail_count(),
        available,
        "An escaped handle retained packets"
    );
    Ok(())
}
