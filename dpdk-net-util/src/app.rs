//! DpdkApp builder and runner.

use crate::context::WorkerContext;

use dpdk_net::api::rte::eth::{EthConf, EthDev, EthDevBuilder, RxQueueConf, TxQueueConf, rss_hf};
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::{
    ArpFanout, DpdkDevice, Ipv4FragmentConfig, Ipv4FragmentDispatch, Ipv4TcpRss,
};
use dpdk_net::runtime::{
    Reactor, ReactorHandle, TcpPortRegistry, TcpRssPolicy, UdpPortRegistry, UdpRssPolicy,
};

use smoltcp::iface::{Config, Interface};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Address};

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::runtime::Builder;
use tracing::{debug, error, info, warn};

mod polling;
pub use polling::PollMode;
use polling::{Interrupt, WorkerLifecycle};

/// Default headroom reserved at the front of each mbuf
const DEFAULT_MBUF_HEADROOM: usize = 128;

/// Default data room size for mbufs
const DEFAULT_MBUF_DATA_ROOM_SIZE: u16 = 2048 + DEFAULT_MBUF_HEADROOM as u16;

/// Default MTU
const DEFAULT_MTU: usize = 1500;

struct FragmentSetup {
    rss: Arc<Ipv4TcpRss>,
    config: Ipv4FragmentConfig,
    provenance: &'static str,
}

struct PreparedWorkers {
    port_id: u16,
    pool: Arc<MemPool>,
    mac: EthernetAddress,
    ip: Ipv4Address,
    gateway: Ipv4Address,
    lcores: Vec<Lcore>,
    fragments: Option<FragmentSetup>,
    tcp_rss: Option<TcpRssPolicy>,
    udp_rss: Option<UdpRssPolicy>,
    interrupts: Option<Vec<Interrupt>>,
}

struct WorkerSetup {
    port_id: u16,
    pool: Arc<MemPool>,
    mac: EthernetAddress,
    ip: Ipv4Address,
    gateway: Ipv4Address,
    remaining_applications: AtomicUsize,
    remaining_workers: AtomicUsize,
    tcp: Option<TcpSetup>,
    udp: Option<UdpSetup>,
    failed: AtomicBool,
    failure: Mutex<Option<String>>,
    lifecycle: Option<WorkerLifecycle>,
}

struct TcpSetup {
    ports: TcpPortRegistry,
    rss: TcpRssPolicy,
}

struct UdpSetup {
    ports: UdpPortRegistry,
    rss: UdpRssPolicy,
}

impl WorkerSetup {
    fn drained(&self) -> bool {
        self.remaining_workers.load(Ordering::Acquire) == 0
    }

    fn fail(&self, message: String) {
        let mut failure = self.failure.lock().expect("Worker failure lock poisoned");
        error!(%message, "Application worker group failed");
        match &mut *failure {
            Some(existing) => {
                existing.push_str("; ");
                existing.push_str(&message);
            }
            None => *failure = Some(message),
        }
        self.failed.store(true, Ordering::Release);
        if let Some(tcp) = &self.tcp {
            tcp.ports.close();
        }
        if let Some(udp) = &self.udp {
            udp.ports.close();
        }
        if let Some(lifecycle) = &self.lifecycle {
            lifecycle.fail();
        }
    }
}

struct WorkerSocketScope(ReactorHandle);

impl Drop for WorkerSocketScope {
    fn drop(&mut self) {
        if !self.0.is_shutdown() || self.0.cleanup_pending() || self.0.socket_count() != 0 {
            self.0.abort_sockets();
        }
    }
}

/// Builder for configuring and running a DPDK application.
///
/// `DpdkApp` uses DPDK's native lcore threading model, where:
/// - EAL creates lcore threads during `rte_eal_init()`
/// - Each lcore gets its own RX/TX queue
/// - Queue count equals lcore count
///
/// See the crate-level examples for EAL initialization and application setup.
pub struct DpdkApp {
    port_id: u16,
    ip_addr: Option<Ipv4Address>,
    gateway: Option<Ipv4Address>,
    mbufs_per_queue: u32,
    rx_desc: u16,
    tx_desc: u16,
    tcp_active_open_rss: bool,
    udp_client_rss: bool,
    poll_mode: PollMode,
}

impl Default for DpdkApp {
    fn default() -> Self {
        Self::new()
    }
}

impl DpdkApp {
    /// Create a new DpdkApp builder.
    pub fn new() -> Self {
        Self {
            port_id: 0,
            ip_addr: None,
            gateway: None,
            mbufs_per_queue: 8192,
            rx_desc: 1024,
            tx_desc: 1024,
            tcp_active_open_rss: false,
            udp_client_rss: false,
            poll_mode: PollMode::Busy,
        }
    }

    /// Set the DPDK port ID (default: 0).
    pub fn eth_dev(mut self, port_id: u16) -> Self {
        self.port_id = port_id;
        self
    }

    /// Set the IP address.
    pub fn ip(mut self, addr: Ipv4Address) -> Self {
        self.ip_addr = Some(addr);
        self
    }

    /// Set the gateway address.
    pub fn gateway(mut self, addr: Ipv4Address) -> Self {
        self.gateway = Some(addr);
        self
    }

    /// Set mbufs per queue (default: 8192).
    pub fn mbufs_per_queue(mut self, count: u32) -> Self {
        self.mbufs_per_queue = count;
        self
    }

    /// Set RX/TX descriptors (default: 1024).
    pub fn descriptors(mut self, rx: u16, tx: u16) -> Self {
        self.rx_desc = rx;
        self.tx_desc = tx;
        self
    }

    /// Select how workers wait for RX. Defaults to continuous busy polling.
    /// Interrupt modes require independent RX interrupt vectors on every queue.
    pub fn poll_mode(mut self, mode: PollMode) -> Self {
        self.poll_mode = mode;
        self
    }

    /// Opt in to IPv4 TCP active opens on the qualified QEMU/virtio RSS profile.
    ///
    /// Requires QEMU in-process RSS, no overriding receive rules, and stable
    /// configuration. Unsupported/unreadable profiles fail before worker launch.
    /// Single-queue operation needs no RSS policy and keeps its existing behavior.
    pub fn tcp_active_open_rss(mut self) -> Self {
        self.tcp_active_open_rss = true;
        self
    }

    /// Opt in to fixed-peer IPv4 UDP clients on the QEMU/virtio RSS profile.
    ///
    /// Independent of TCP RSS. Requires in-process RSS, no overriding receive
    /// rules, and stable configuration. Unsupported/unreadable profiles fail
    /// before workers start. Existing unrestricted UDP binds do not gain
    /// client reply-placement guarantees; use `UdpSocket::connect`.
    pub fn udp_client_rss(mut self) -> Self {
        self.udp_client_rss = true;
        self
    }

    /// Run the application.
    ///
    /// Launches work on all worker lcores and runs queue 0 on the main lcore.
    /// Callback completion leaves its local tasks and sockets active until all
    /// callbacks finish. Group shutdown then cancels tasks and closes leftovers.
    /// Await application work that must finish gracefully before returning.
    /// Drop all socket handles before shutdown; escaped sockets fail the group.
    /// Reactors keep polling until every worker's socket and TX cleanup finishes.
    /// There is no cleanup timeout; normal TCP timers still apply.
    ///
    /// # Arguments
    ///
    /// * `server` - Closure that creates the async server/client for each lcore.
    ///   The closure receives a [`WorkerContext`] and should return when done.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - IP address is not set
    /// - Gateway is not set
    /// - No lcores are available
    /// - Ethernet device configuration fails
    pub fn run<F, Fut>(self, server: F)
    where
        F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let ip_addr = self
            .ip_addr
            .expect("IP address not set. Call ip() before run()");
        let gateway = self
            .gateway
            .expect("Gateway not set. Call gateway() before run()");

        // Collect lcores
        let lcores: Vec<Lcore> = Lcore::all().collect();
        let num_queues = lcores.len();

        if num_queues == 0 {
            panic!("No lcores available. Ensure EAL is initialized with -l flag.");
        }

        info!(
            num_lcores = num_queues,
            port_id = self.port_id,
            ip = %ip_addr,
            %gateway,
            "DpdkApp starting"
        );

        // Query device info
        let dev_info = EthDev::new(self.port_id)
            .info()
            .expect("Failed to get device info");
        let reta_size = dev_info.reta_size as usize;
        let tcp_active = self.tcp_active_open_rss && num_queues > 1;
        let udp_active = self.udp_client_rss && num_queues > 1;
        let rss_active = tcp_active || udp_active;
        if rss_active && reta_size == 0 {
            if tcp_active {
                panic!("TCP active opens require a qualified RSS-capable device");
            }
            panic!("UDP clients require a qualified RSS-capable device");
        }

        // Create mempool
        let total_mbufs = self.mbufs_per_queue * num_queues as u32;
        let mempool_config = MemPoolConfig::new()
            .num_mbufs(total_mbufs)
            .data_room_size(DEFAULT_MBUF_DATA_ROOM_SIZE);

        let mempool = Arc::new(
            MemPool::create("dpdk_app_pool", &mempool_config).expect("Failed to create mempool"),
        );

        // Configure ethernet device with RSS if supported
        let eth_conf = if rss_active {
            let flags = rss_hf::NONFRAG_IPV4_TCP
                | if udp_active {
                    rss_hf::NONFRAG_IPV4_UDP
                } else {
                    0
                };
            let mut conf = EthConf::new().rss_with_hash(flags);
            conf.rss_key = Some(dpdk_net::api::rte::eth::RSS_KEY_40.to_vec());
            conf
        } else if reta_size > 0 && num_queues > 1 {
            info!(reta_size, "Enabling RSS for multi-queue");
            EthConf::new().rss_with_hash(rss_hf::NONFRAG_IPV4_TCP | rss_hf::NONFRAG_IPV6_TCP)
        } else {
            if num_queues > 1 {
                warn!(
                    "Device does not support RSS (reta_size=0), multi-queue may not work properly"
                );
            }
            EthConf::new()
        };

        let mut builder = EthDevBuilder::new(self.port_id)
            .eth_conf(eth_conf)
            .nb_rx_queues(num_queues as u16)
            .nb_tx_queues(num_queues as u16)
            .rx_queue_conf(RxQueueConf::new().nb_desc(self.rx_desc))
            .tx_queue_conf(TxQueueConf::new().nb_desc(self.tx_desc));
        if rss_active {
            builder = builder.strict_rss();
        }
        if self.poll_mode != PollMode::Busy {
            builder = builder.rx_interrupts();
        }
        let eth_dev = builder
            .build(&mempool)
            .expect("Failed to configure ethernet device");

        let result = (|| -> dpdk_net::Result<()> {
            let mac = eth_dev.mac_addr()?;
            let mac_addr = EthernetAddress(mac.addr_bytes);

            info!(
                mac = ?mac_addr,
                ip = %ip_addr,
                %gateway,
                queues = num_queues,
                "Ethernet device configured"
            );

            Self::run_prepared(
                PreparedWorkers {
                    port_id: self.port_id,
                    pool: mempool.clone(),
                    mac: mac_addr,
                    ip: ip_addr,
                    gateway,
                    lcores,
                    // The runner owns this started port until every worker has joined.
                    interrupts: unsafe { self.poll_mode.register(&eth_dev)? },
                    fragments: None,
                    tcp_rss: if tcp_active {
                        Some(TcpRssPolicy::query(
                            self.port_id,
                            ip_addr,
                            u16::try_from(num_queues)?,
                        )?)
                    } else {
                        None
                    },
                    udp_rss: if udp_active {
                        Some(UdpRssPolicy::query(
                            self.port_id,
                            ip_addr,
                            u16::try_from(num_queues)?,
                        )?)
                    } else {
                        None
                    },
                },
                server,
            )
        })();

        info!("All workers finished, cleaning up");
        let stopped = eth_dev.stop();
        let closed = eth_dev.close();
        if let Err(cause) = stopped {
            error!(%cause, "Failed to stop application device");
        }
        if let Err(cause) = closed {
            error!(%cause, "Failed to close application device");
        }
        drop(mempool);
        result
            .and(stopped.map_err(Into::into))
            .and(closed.map_err(Into::into))
            .expect("DPDK application failed");
        info!("DpdkApp shutdown complete");
    }

    fn run_prepared<F, Fut>(prepared: PreparedWorkers, server: F) -> dpdk_net::Result<()>
    where
        F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let num_queues = prepared.lcores.len();
        if num_queues == 0 {
            return Err("No prepared application workers".into());
        }
        let lifecycle = prepared
            .interrupts
            .as_ref()
            .map(|_| WorkerLifecycle::new(num_queues));
        let interrupts = match prepared.interrupts {
            Some(queues) if queues.len() == num_queues => {
                queues.into_iter().map(Some).collect::<Vec<_>>()
            }
            Some(_) => return Err("RX interrupt count does not match application workers".into()),
            None => (0..num_queues).map(|_| None).collect(),
        };
        let fragment_endpoints = if let Some(fragments) = prepared.fragments {
            fragments
                .config
                .reassembly
                .validate_for_pool(&prepared.pool)?;
            if usize::from(fragments.rss.queues()) != num_queues
                || EthDev::new(prepared.port_id).info()?.nb_rx_queues != fragments.rss.queues()
            {
                return Err("Fragment steering does not match configured workers/queues".into());
            }
            info!(
                source = fragments.provenance,
                "Using explicitly prepared fragment steering"
            );
            Ipv4FragmentDispatch::new(fragments.rss, fragments.config)?
                .into_iter()
                .map(Some)
                .collect::<Vec<_>>()
        } else {
            (0..num_queues).map(|_| None).collect()
        };
        let tcp = if let Some(policy) = prepared.tcp_rss {
            if policy.domain() != (prepared.port_id, prepared.ip, u16::try_from(num_queues)?) {
                return Err("TCP RSS policy does not match application workers".into());
            }
            Some(TcpSetup {
                ports: TcpPortRegistry::new(
                    prepared.port_id,
                    prepared.ip,
                    u16::try_from(num_queues)?,
                )?,
                rss: policy,
            })
        } else {
            None
        };
        let udp = if let Some(policy) = prepared.udp_rss {
            if policy.domain() != (prepared.port_id, prepared.ip, u16::try_from(num_queues)?) {
                return Err("UDP RSS policy does not match application workers".into());
            }
            Some(UdpSetup {
                ports: UdpPortRegistry::new(
                    prepared.port_id,
                    prepared.ip,
                    u16::try_from(num_queues)?,
                )?,
                rss: policy,
            })
        } else {
            None
        };
        let setup = Arc::new(WorkerSetup {
            port_id: prepared.port_id,
            pool: prepared.pool,
            mac: prepared.mac,
            ip: prepared.ip,
            gateway: prepared.gateway,
            remaining_applications: AtomicUsize::new(num_queues),
            remaining_workers: AtomicUsize::new(num_queues),
            tcp,
            udp,
            failed: AtomicBool::new(false),
            failure: Mutex::new(None),
            lifecycle,
        });
        let arp_endpoints = if num_queues > 1 {
            info!("Multi-queue mode: distributing ARP replies from queue zero");
            let queue_ids: Vec<_> = (0..num_queues as u16).collect();
            ArpFanout::new(&queue_ids)?.into_iter().map(Some).collect()
        } else {
            vec![None]
        };

        // Wrap server in Arc for sharing
        let server = Arc::new(server);

        // Launch on worker lcores (all except main)
        let mut main = None;
        let mut launched = Vec::new();

        for ((((queue_id, lcore), arp_endpoint), fragment_endpoint), interrupt) in prepared
            .lcores
            .iter()
            .enumerate()
            .zip(arp_endpoints)
            .zip(fragment_endpoints)
            .zip(interrupts)
        {
            if lcore.is_main() {
                main = Some((queue_id as u16, arp_endpoint, fragment_endpoint, interrupt));
                continue; // Run on main thread after launching workers
            }

            let worker_setup = setup.clone();
            let server = server.clone();
            let queue_id = queue_id as u16;

            let launch = lcore.launch(move || {
                Self::run_worker(
                    queue_id,
                    arp_endpoint,
                    fragment_endpoint,
                    interrupt,
                    worker_setup,
                    server,
                )
            });
            if let Err(cause) = launch {
                // Other launched workers must be cancelled before returning.
                setup.fail(cause.to_string());
                break;
            }
            launched.push(*lcore);
        }

        // Run main queue on main lcore
        if !setup.failed.load(Ordering::Acquire) {
            let (queue, arp, fragments, interrupt) =
                main.expect("Main lcore is missing from the worker group");
            Self::run_worker(queue, arp, fragments, interrupt, setup.clone(), server);
        }

        for lcore in launched {
            lcore.wait();
        }

        let failure = setup
            .failure
            .lock()
            .expect("Worker failure lock poisoned")
            .take();
        match failure {
            Some(message) => Err(message.into()),
            None => Ok(()),
        }
    }

    fn run_worker<F, Fut>(
        queue: u16,
        arp: Option<ArpFanout>,
        fragments: Option<Ipv4FragmentDispatch>,
        interrupt: Option<Interrupt>,
        setup: Arc<WorkerSetup>,
        server: Arc<F>,
    ) -> i32
    where
        F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        // A Rust panic must never unwind across DPDK's C lcore callback.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Self::run_local_worker(queue, arp, fragments, interrupt, setup.clone(), server)
        }));
        if let Err(payload) = result {
            let message = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("non-string panic payload");
            setup.fail(format!("Worker {queue} panicked: {message}"));
            -1
        } else {
            0
        }
    }

    fn prepare_reactor(
        queue_id: u16,
        arp_endpoint: Option<ArpFanout>,
        fragment_endpoint: Option<Ipv4FragmentDispatch>,
        setup: &WorkerSetup,
    ) -> Reactor<DpdkDevice> {
        // Create DPDK device for this queue
        let rxq = RxQueue::new(setup.port_id, queue_id);
        let txq = TxQueue::new(setup.port_id, queue_id);
        let mbuf_capacity = DEFAULT_MBUF_DATA_ROOM_SIZE as usize - DEFAULT_MBUF_HEADROOM;
        let mut device = DpdkDevice::new(rxq, txq, setup.pool.clone(), DEFAULT_MTU, mbuf_capacity);

        if let Some(endpoint) = arp_endpoint {
            device = device
                .with_arp_fanout(endpoint)
                .expect("Failed to attach ARP endpoint");
        }
        if let Some(endpoint) = fragment_endpoint {
            device = device
                .with_ipv4_fragment_dispatch(endpoint, setup.mac, setup.ip)
                .expect("Failed to attach fragment dispatch");
        }

        // Configure smoltcp interface
        let config = Config::new(setup.mac.into());
        let mut iface = Interface::new(
            config,
            &mut device,
            Instant::from(std::time::Instant::now()),
        );

        iface.update_ip_addrs(|ip_addrs| {
            ip_addrs
                .push(IpCidr::new(IpAddress::Ipv4(setup.ip), 24))
                .unwrap();
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(setup.gateway)
            .unwrap();

        let reactor = if let Some(tcp) = &setup.tcp {
            Reactor::new_with_tcp_ports(device, iface, tcp.ports.clone())
                .expect("Failed to attach TCP port registry")
                .with_tcp_rss(tcp.rss.clone())
                .expect("Failed to attach TCP RSS policy")
        } else {
            Reactor::new(device, iface)
        };
        if let Some(udp) = &setup.udp {
            reactor
                .with_udp_ports(udp.ports.clone())
                .expect("Failed to attach UDP port registry")
                .with_udp_rss(udp.rss.clone())
                .expect("Failed to attach UDP RSS policy")
        } else {
            reactor
        }
    }

    fn run_local_worker<F, Fut>(
        queue_id: u16,
        arp: Option<ArpFanout>,
        fragments: Option<Ipv4FragmentDispatch>,
        interrupt: Option<Interrupt>,
        setup: Arc<WorkerSetup>,
        server: Arc<F>,
    ) where
        F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let lcore = Lcore::current().expect("Not running on an lcore");
        debug!(queue_id, lcore_id = lcore.id(), "Worker starting");
        let reactor = Self::prepare_reactor(queue_id, arp, fragments, &setup);
        let handle = reactor.handle();
        let ctx = WorkerContext {
            lcore,
            queue_id,
            socket_id: lcore.socket_id(),
            reactor: handle.clone(),
        };
        let mut builder = Builder::new_current_thread();
        if interrupt.is_some() {
            builder.enable_io().enable_time();
        }
        let rt = builder.build().expect("Failed to create worker runtime");
        rt.block_on(async {
            let work = async {
                let sockets = WorkerSocketScope(handle.clone());
                let app = tokio::task::LocalSet::new();
                app.run_until(async {
                    server(ctx).await;
                    let last = setup.remaining_applications.fetch_sub(1, Ordering::AcqRel) == 1;
                    if let Some(lifecycle) = &setup.lifecycle {
                        lifecycle.callback_done(last).await;
                    } else {
                        while setup.remaining_applications.load(Ordering::Acquire) != 0 {
                            tokio::task::yield_now().await;
                        }
                    }
                })
                .await;
                drop(app);
                handle.shutdown_sockets();
                while handle.cleanup_pending() {
                    tokio::task::yield_now().await;
                }
                let retained = handle.socket_count();
                if retained != 0 {
                    setup.fail(format!(
                        "Worker {queue_id} retained {retained} sockets after local task cancellation"
                    ));
                    return;
                }
                drop(sockets);
                setup.remaining_workers.fetch_sub(1, Ordering::AcqRel);
                while !setup.drained() {
                    tokio::task::yield_now().await;
                }
            };
            if let Some(interrupt) = interrupt {
                if let Err(error) = interrupt.run(&setup, reactor, work).await {
                    setup.fail(format!("Port {} queue {queue_id}: {error}", setup.port_id));
                }
                return;
            }
            let cancel = Rc::new(Cell::new(false));
            let mut polling = Box::pin(reactor.run(cancel.clone()));
            let mut reactor_finished = false;
            tokio::select! {
                _ = work => {}
                _ = &mut polling => {
                    reactor_finished = true;
                    if !setup.drained() {
                        let reason = if handle.tcp_group_closed() {
                            "closed TCP group admission"
                        } else if handle.udp_group_closed() {
                            "closed UDP group admission"
                        } else {
                            "reactor exited unexpectedly"
                        };
                        setup.fail(format!("Worker {queue_id} {reason}"));
                    }
                }
                _ = async {
                    while !setup.failed.load(Ordering::Acquire)
                        && !handle.tcp_group_closed()
                        && !handle.udp_group_closed()
                    {
                        tokio::task::yield_now().await;
                    }
                } => {
                    if setup.failed.load(Ordering::Acquire) || !setup.drained() {
                        setup.fail(format!("Worker {queue_id} cancelled after group failure"));
                    }
                }
            }
            if setup.failed.load(Ordering::Acquire)
                || !handle.is_shutdown()
                || handle.cleanup_pending()
            {
                handle.abort_sockets();
            }
            cancel.set(true);
            if !reactor_finished {
                polling.await;
            }
        });

        debug!(queue_id, "Worker finished");
    }
}

#[cfg(test)]
mod tests;
