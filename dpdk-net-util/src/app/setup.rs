//! Device lifetime, validated network configuration and per-queue resources.

use super::interrupt::Interrupt;
use super::{DpdkApp, PollMode};
use dpdk_net::api::rte::eth::{EthConf, EthDev, EthDevBuilder, RxQueueConf, TxQueueConf, rss_hf};
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::{
    ArpFanout, DpdkDevice, Ipv4FragmentConfig, Ipv4FragmentDispatch, Ipv4TcpRss,
};
use dpdk_net::runtime::{Reactor, TcpPortRegistry, TcpRssPolicy, UdpPortRegistry, UdpRssPolicy};
use smoltcp::iface::{Config, Interface};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Address};
use std::sync::Arc;
use tracing::{error, info, warn};

/// Default headroom reserved at the front of each mbuf
const DEFAULT_MBUF_HEADROOM: usize = 128;

/// Default data room size for mbufs
const DEFAULT_MBUF_DATA_ROOM_SIZE: u16 = 2048 + DEFAULT_MBUF_HEADROOM as u16;

/// Default MTU
const DEFAULT_MTU: usize = 1500;

/// Explicit steering for reassembled packets. Ordinary RSS configuration
/// alone does not establish that all wire fragments reach queue zero.
pub(super) struct FragmentSetup {
    pub(super) rss: Arc<Ipv4TcpRss>,
    pub(super) config: Ipv4FragmentConfig,
    pub(super) provenance: &'static str,
}

/// Port-wide inputs before launch. The position in `lcores`, not the
/// potentially sparse EAL lcore ID, determines each worker's queue ID.
pub(super) struct PreparedWorkers {
    pub(super) port_id: u16,
    pub(super) pool: Arc<MemPool>,
    pub(super) mac: EthernetAddress,
    pub(super) ip: Ipv4Address,
    pub(super) gateway: Ipv4Address,
    pub(super) lcores: Vec<Lcore>,
    pub(super) fragments: Option<FragmentSetup>,
    pub(super) tcp_rss: Option<TcpRssPolicy>,
    pub(super) udp_rss: Option<UdpRssPolicy>,
    pub(super) interrupts: Option<Vec<Interrupt>>,
}

/// Shared network identity, packet pool and port reservations. Each worker
/// builds its own smoltcp interface and socket set from this configuration.
pub(super) struct Network {
    pub(super) port_id: u16,
    pool: Arc<MemPool>,
    mac: EthernetAddress,
    ip: Ipv4Address,
    gateway: Ipv4Address,
    tcp: Option<TcpSetup>,
    udp: Option<UdpSetup>,
}

struct TcpSetup {
    ports: TcpPortRegistry,
    rss: TcpRssPolicy,
}

struct UdpSetup {
    ports: UdpPortRegistry,
    rss: UdpRssPolicy,
}

/// Resources moved together to one lcore. The inbox endpoints and interrupt
/// registration must belong to the same queue as the RX/TX pair.
pub(super) struct Worker {
    pub(super) lcore: Lcore,
    pub(super) queue: u16,
    pub(super) arp: Option<ArpFanout>,
    pub(super) fragments: Option<Ipv4FragmentDispatch>,
    pub(super) interrupt: Option<Interrupt>,
}

impl DpdkApp {
    /// Keep the port and pool alive across the entire run, including joins.
    /// The callback must not return while any worker still uses the device.
    pub(super) fn with_device(self, run: impl FnOnce(PreparedWorkers) -> dpdk_net::Result<()>) {
        assert!(
            Lcore::current().is_some_and(|lcore| lcore.is_main()),
            "DpdkApp::run must be called on the EAL main lcore"
        );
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

        // Outbound connections depend on predictable reply placement. Unlike
        // best-effort server RSS, they require a known key and verified policy.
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

        // The final callback reference can run user Drop code after workers join.
        // Resume any unwind only after closing the port with its pool still alive.
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> dpdk_net::Result<()> {
                let mac = eth_dev.mac_addr()?;
                let mac_addr = EthernetAddress(mac.addr_bytes);

                info!(
                    mac = ?mac_addr,
                    ip = %ip_addr,
                    %gateway,
                    queues = num_queues,
                    "Ethernet device configured"
                );

                run(PreparedWorkers {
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
                })
            }));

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
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            .and(stopped.map_err(Into::into))
            .and(closed.map_err(Into::into))
            .expect("DPDK application failed");
        info!("DpdkApp shutdown complete");
    }
}

impl PreparedWorkers {
    /// Validate queue counts and steering before moving any endpoint to a
    /// worker. A short zip here would silently leave a queue without a wakeup.
    pub(super) fn prepare(self) -> dpdk_net::Result<(Network, Vec<Worker>)> {
        let num_queues = self.lcores.len();
        if num_queues == 0 {
            return Err("No prepared application workers".into());
        }
        let queues = u16::try_from(num_queues)?;
        if self
            .interrupts
            .as_ref()
            .is_some_and(|rx| rx.len() != num_queues)
        {
            return Err("RX interrupt count does not match application workers".into());
        }
        let mut workers: Vec<_> = self
            .lcores
            .into_iter()
            .enumerate()
            .map(|(id, lcore)| Worker {
                lcore,
                queue: id as u16,
                arp: None,
                fragments: None,
                interrupt: None,
            })
            .collect();
        if let Some(interrupts) = self.interrupts {
            for (worker, interrupt) in workers.iter_mut().zip(interrupts) {
                worker.interrupt = Some(interrupt);
            }
        }
        if num_queues > 1 {
            info!("Multi-queue mode: distributing ARP replies from queue zero");
            let endpoints = ArpFanout::new(&(0..queues).collect::<Vec<_>>())?;
            for (worker, endpoint) in workers.iter_mut().zip(endpoints) {
                worker.arp = Some(endpoint);
            }
        }
        if let Some(fragments) = self.fragments {
            fragments.config.reassembly.validate_for_pool(&self.pool)?;
            if fragments.rss.queues() != queues
                || EthDev::new(self.port_id).info()?.nb_rx_queues != queues
            {
                return Err("Fragment steering does not match configured workers/queues".into());
            }
            info!(
                source = fragments.provenance,
                "Using explicitly prepared fragment steering"
            );
            let endpoints = Ipv4FragmentDispatch::new(fragments.rss, fragments.config)?;
            for (worker, endpoint) in workers.iter_mut().zip(endpoints) {
                worker.fragments = Some(endpoint);
            }
        }

        let domain = (self.port_id, self.ip, queues);
        let tcp = if let Some(rss) = self.tcp_rss {
            if rss.domain() != domain {
                return Err("TCP RSS policy does not match application workers".into());
            }
            Some(TcpSetup {
                ports: TcpPortRegistry::new(self.port_id, self.ip, queues)?,
                rss,
            })
        } else {
            None
        };
        let udp = if let Some(rss) = self.udp_rss {
            if rss.domain() != domain {
                return Err("UDP RSS policy does not match application workers".into());
            }
            Some(UdpSetup {
                ports: UdpPortRegistry::new(self.port_id, self.ip, queues)?,
                rss,
            })
        } else {
            None
        };
        let network = Network {
            port_id: self.port_id,
            pool: self.pool,
            mac: self.mac,
            ip: self.ip,
            gateway: self.gateway,
            tcp,
            udp,
        };
        Ok((network, workers))
    }
}

impl Network {
    /// Prevent new reservations on peer queues without releasing live leases.
    pub(super) fn close_admission(&self) {
        if let Some(tcp) = &self.tcp {
            tcp.ports.close();
        }
        if let Some(udp) = &self.udp {
            udp.ports.close();
        }
    }

    /// Construct the non-`Send` network stack on its owner, after lcore launch.
    pub(super) fn reactor(
        &self,
        queue_id: u16,
        arp_endpoint: Option<ArpFanout>,
        fragment_endpoint: Option<Ipv4FragmentDispatch>,
    ) -> Reactor<DpdkDevice> {
        // Create DPDK device for this queue
        let rxq = RxQueue::new(self.port_id, queue_id);
        let txq = TxQueue::new(self.port_id, queue_id);
        let mbuf_capacity = DEFAULT_MBUF_DATA_ROOM_SIZE as usize - DEFAULT_MBUF_HEADROOM;
        let mut device = DpdkDevice::new(rxq, txq, self.pool.clone(), DEFAULT_MTU, mbuf_capacity);

        if let Some(endpoint) = arp_endpoint {
            device = device
                .with_arp_fanout(endpoint)
                .expect("Failed to attach ARP endpoint");
        }
        if let Some(endpoint) = fragment_endpoint {
            device = device
                .with_ipv4_fragment_dispatch(endpoint, self.mac, self.ip)
                .expect("Failed to attach fragment dispatch");
        }

        // Use the same monotonic time base as reactor turns and idle deadlines.
        let config = Config::new(self.mac.into());
        let mut iface = Interface::new(
            config,
            &mut device,
            Instant::from(std::time::Instant::now()),
        );

        iface.update_ip_addrs(|ip_addrs| {
            ip_addrs
                .push(IpCidr::new(IpAddress::Ipv4(self.ip), 24))
                .unwrap();
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(self.gateway)
            .unwrap();

        // Attach each protocol's shared port registry before its RSS policy.
        // The reactor checks the policy against that registry's port, IP and queues.
        let reactor = if let Some(tcp) = &self.tcp {
            Reactor::new_with_tcp_ports(device, iface, tcp.ports.clone())
                .expect("Failed to attach TCP port registry")
                .with_tcp_rss(tcp.rss.clone())
                .expect("Failed to attach TCP RSS policy")
        } else {
            Reactor::new(device, iface)
        };
        if let Some(udp) = &self.udp {
            reactor
                .with_udp_ports(udp.ports.clone())
                .expect("Failed to attach UDP port registry")
                .with_udp_rss(udp.rss.clone())
                .expect("Failed to attach UDP RSS policy")
        } else {
            reactor
        }
    }
}
