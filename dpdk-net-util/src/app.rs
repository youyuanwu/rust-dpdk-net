//! DpdkApp builder and runner.

use crate::context::WorkerContext;

use dpdk_net::api::rte::eth::{EthConf, EthDev, EthDevBuilder, RxQueueConf, TxQueueConf, rss_hf};
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::{
    ArpFanout, DpdkDevice, Ipv4FragmentConfig, Ipv4FragmentDispatch, Ipv4TcpRss,
};
use dpdk_net::runtime::Reactor;

use smoltcp::iface::{Config, Interface};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Address};

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::runtime::Builder;
use tracing::{debug, info, warn};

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
}

struct WorkerSetup {
    port_id: u16,
    pool: Arc<MemPool>,
    mac: EthernetAddress,
    ip: Ipv4Address,
    gateway: Ipv4Address,
    coordinated: bool,
    remaining: AtomicUsize,
}

struct WorkerCompletion<'a>(&'a AtomicUsize);

impl Drop for WorkerCompletion<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Builder for configuring and running a DPDK application.
///
/// `DpdkApp` uses DPDK's native lcore threading model, where:
/// - EAL creates lcore threads during `rte_eal_init()`
/// - Each lcore gets its own RX/TX queue
/// - Queue count equals lcore count
///
/// # Example
///
/// ```ignore
/// use dpdk_net::api::rte::eal::EalBuilder;
/// use dpdk_net_util::DpdkApp;
/// use dpdk_net::socket::TcpListener;
/// use smoltcp::wire::Ipv4Address;
///
/// fn main() {
///     let _eal = EalBuilder::new()
///         .core_list("0-3")
///         .allow("0000:00:04.0")
///         .init()
///         .expect("EAL init failed");
///     
///     DpdkApp::new()
///         .eth_dev(0)
///         .ip(Ipv4Address::new(10, 0, 0, 10))
///         .gateway(Ipv4Address::new(10, 0, 0, 1))
///         .run(|ctx| async move {
///             let listener = TcpListener::bind(&ctx.reactor, 8080, 4096, 4096).unwrap();
///             // ... serve until done, then return
///         });
/// }
/// ```
pub struct DpdkApp {
    port_id: u16,
    ip_addr: Option<Ipv4Address>,
    gateway: Option<Ipv4Address>,
    mbufs_per_queue: u32,
    rx_desc: u16,
    tx_desc: u16,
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

    /// Run the application.
    ///
    /// Launches work on all worker lcores and runs queue 0 on the main lcore.
    /// Blocks until all worker closures return.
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

        // Create mempool
        let total_mbufs = self.mbufs_per_queue * num_queues as u32;
        let mempool_config = MemPoolConfig::new()
            .num_mbufs(total_mbufs)
            .data_room_size(DEFAULT_MBUF_DATA_ROOM_SIZE);

        let mempool = Arc::new(
            MemPool::create("dpdk_app_pool", &mempool_config).expect("Failed to create mempool"),
        );

        // Configure ethernet device with RSS if supported
        let eth_conf = if reta_size > 0 && num_queues > 1 {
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

        let eth_dev = EthDevBuilder::new(self.port_id)
            .eth_conf(eth_conf)
            .nb_rx_queues(num_queues as u16)
            .nb_tx_queues(num_queues as u16)
            .rx_queue_conf(RxQueueConf::new().nb_desc(self.rx_desc))
            .tx_queue_conf(TxQueueConf::new().nb_desc(self.tx_desc))
            .build(&mempool)
            .expect("Failed to configure ethernet device");

        // Get MAC address
        let mac = eth_dev.mac_addr().expect("Failed to get MAC address");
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
                fragments: None,
            },
            server,
        )
        .expect("Failed to prepare application workers");

        info!("All workers finished, cleaning up");
        let _ = eth_dev.stop();
        let _ = eth_dev.close();
        drop(mempool);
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
        let coordinated = fragment_endpoints.iter().any(Option::is_some);
        let setup = Arc::new(WorkerSetup {
            port_id: prepared.port_id,
            pool: prepared.pool,
            mac: prepared.mac,
            ip: prepared.ip,
            gateway: prepared.gateway,
            coordinated,
            remaining: AtomicUsize::new(num_queues),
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
        let _main_lcore = Lcore::main();
        let mut main_queue_id = 0u16;
        let mut main_arp_endpoint = None;
        let mut main_fragment_endpoint = None;

        for (((queue_id, lcore), arp_endpoint), fragment_endpoint) in prepared
            .lcores
            .iter()
            .enumerate()
            .zip(arp_endpoints)
            .zip(fragment_endpoints)
        {
            if lcore.is_main() {
                main_queue_id = queue_id as u16;
                main_arp_endpoint = arp_endpoint;
                main_fragment_endpoint = fragment_endpoint;
                continue; // Run on main thread after launching workers
            }

            let setup = setup.clone();
            let server = server.clone();
            let queue_id = queue_id as u16;

            lcore
                .launch(move || {
                    Self::run_worker(queue_id, arp_endpoint, fragment_endpoint, setup, server);
                    0
                })
                .expect("Failed to launch on worker lcore");
        }

        // Run main queue on main lcore
        Self::run_worker(
            main_queue_id,
            main_arp_endpoint,
            main_fragment_endpoint,
            setup,
            server,
        );

        // Wait for all workers to finish
        Lcore::wait_all_workers();

        Ok(())
    }

    /// Run a single worker on the current lcore.
    fn run_worker<F, Fut>(
        queue_id: u16,
        arp_endpoint: Option<ArpFanout>,
        fragment_endpoint: Option<Ipv4FragmentDispatch>,
        setup: Arc<WorkerSetup>,
        server: Arc<F>,
    ) where
        F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let lcore = Lcore::current().expect("Not running on an lcore");
        debug!(
            queue_id,
            lcore_id = lcore.id(),
            socket_id = lcore.socket_id(),
            "Worker starting"
        );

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

        // Create tokio runtime
        let rt = Builder::new_current_thread().build().unwrap();
        let local = tokio::task::LocalSet::new();

        local.block_on(&rt, async {
            // Create reactor
            let reactor = Reactor::new(device, iface);
            let handle = reactor.handle();

            // Reactor cancel flag
            let reactor_cancel = Rc::new(Cell::new(false));
            let reactor_cancel_clone = reactor_cancel.clone();

            // Spawn reactor
            let reactor_task = tokio::task::spawn_local(async move {
                reactor.run(reactor_cancel_clone).await;
            });

            // Create worker context
            let ctx = WorkerContext {
                lcore,
                queue_id,
                socket_id: lcore.socket_id(),
                reactor: handle,
            };

            // Run user's server/client
            let completion = WorkerCompletion(&setup.remaining);
            server(ctx).await;
            drop(completion);
            if setup.coordinated {
                while setup.remaining.load(Ordering::Acquire) != 0 {
                    tokio::task::yield_now().await;
                }
            }

            // Signal reactor to stop
            reactor_cancel.set(true);
            reactor_task.await.expect("Application reactor task failed");
        });

        debug!(queue_id, "Worker finished");
    }
}

#[cfg(test)]
mod tests;
