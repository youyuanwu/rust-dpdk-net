//! Shared network identity, protocol reservations and per-queue endpoints.

use super::device::MBUF_CAPACITY;
use super::worker::WorkerResources;
use crate::TokioRuntime;
use dpdk_net::api::rte::eth::EthDev;
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::api::rte::pktmbuf::MemPool;
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::{
    ArpFanout, DpdkDevice, Ipv4FragmentConfig, Ipv4FragmentDispatch, Ipv4TcpRss,
};
use dpdk_net::runtime::{
    Reactor, Runtime, RxRegistration, TcpPortRegistry, TcpRssPolicy, UdpPortRegistry, UdpRssPolicy,
};
use smoltcp::iface::{Config, Interface};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, IpAddress, IpCidr, Ipv4Address};
use std::sync::Arc;
use tracing::info;

/// Default MTU
const DEFAULT_MTU: usize = 1500;

/// Explicit steering for reassembled packets. Ordinary RSS configuration
/// alone does not establish that all wire fragments reach queue zero.
pub(super) struct FragmentSetup {
    pub(super) rss: Arc<Ipv4TcpRss>,
    pub(super) config: Ipv4FragmentConfig,
    pub(super) provenance: &'static str,
}

impl FragmentSetup {
    fn endpoints(
        self,
        port_id: u16,
        queues: u16,
        pool: &MemPool,
    ) -> dpdk_net::Result<Vec<Ipv4FragmentDispatch>> {
        self.config.reassembly.validate_for_pool(pool)?;
        if self.rss.queues() != queues || EthDev::new(port_id).info()?.nb_rx_queues != queues {
            return Err("Fragment steering does not match configured workers/queues".into());
        }
        info!(
            source = self.provenance,
            "Using explicitly prepared fragment steering"
        );
        Ok(Ipv4FragmentDispatch::new(self.rss, self.config)?)
    }
}

/// Port-wide inputs before launch. The position in `lcores`, not the
/// potentially sparse EAL lcore ID, determines each worker's queue ID.
pub(super) struct NetworkSetup {
    pub(super) port_id: u16,
    pub(super) pool: Arc<MemPool>,
    pub(super) mac: EthernetAddress,
    pub(super) ip: Ipv4Address,
    pub(super) gateway: Ipv4Address,
    pub(super) lcores: Vec<Lcore>,
    pub(super) arp_queue: u16,
    pub(super) enable_time: bool,
    pub(super) fragments: Option<FragmentSetup>,
    pub(super) tcp_rss: Option<TcpRssPolicy>,
    pub(super) udp_rss: Option<UdpRssPolicy>,
    pub(super) interrupts: Option<Vec<RxRegistration>>,
}

/// Shared network identity, packet pool and port reservations. Each worker
/// builds its own smoltcp interface and socket set from this configuration.
pub(super) struct SharedNetwork {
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

impl TcpSetup {
    fn new(rss: TcpRssPolicy, domain: (u16, Ipv4Address, u16)) -> dpdk_net::Result<Self> {
        if rss.domain() != domain {
            return Err("TCP RSS policy does not match application workers".into());
        }
        let (port, ip, queues) = domain;
        let ports = TcpPortRegistry::new(port, ip, queues)?;
        Ok(Self { ports, rss })
    }
}

struct UdpSetup {
    ports: UdpPortRegistry,
    rss: UdpRssPolicy,
}

impl UdpSetup {
    fn new(rss: UdpRssPolicy, domain: (u16, Ipv4Address, u16)) -> dpdk_net::Result<Self> {
        if rss.domain() != domain {
            return Err("UDP RSS policy does not match application workers".into());
        }
        let (port, ip, queues) = domain;
        let ports = UdpPortRegistry::new(port, ip, queues)?;
        Ok(Self { ports, rss })
    }
}

impl NetworkSetup {
    /// Validate queue counts and steering before moving any endpoint to a
    /// worker. A short zip here would silently leave a queue without a wakeup.
    pub(super) fn prepare(self) -> dpdk_net::Result<(SharedNetwork, Vec<WorkerResources>)> {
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
            .map(|(id, lcore)| WorkerResources {
                lcore,
                queue: id as u16,
                enable_time: self.enable_time,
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
            info!(arp_queue = self.arp_queue, "Distributing ARP replies");
            let endpoints =
                ArpFanout::with_producer(&(0..queues).collect::<Vec<_>>(), self.arp_queue)?;
            for (worker, endpoint) in workers.iter_mut().zip(endpoints) {
                worker.arp = Some(endpoint);
            }
        }
        if let Some(fragments) = self.fragments {
            let endpoints = fragments.endpoints(self.port_id, queues, &self.pool)?;
            for (worker, endpoint) in workers.iter_mut().zip(endpoints) {
                worker.fragments = Some(endpoint);
            }
        }

        let domain = (self.port_id, self.ip, queues);
        let network = SharedNetwork {
            port_id: self.port_id,
            pool: self.pool,
            mac: self.mac,
            ip: self.ip,
            gateway: self.gateway,
            tcp: self
                .tcp_rss
                .map(|rss| TcpSetup::new(rss, domain))
                .transpose()?,
            udp: self
                .udp_rss
                .map(|rss| UdpSetup::new(rss, domain))
                .transpose()?,
        };
        Ok((network, workers))
    }
}

impl SharedNetwork {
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
    pub(super) fn create_reactor(
        &self,
        queue_id: u16,
        arp_endpoint: Option<ArpFanout>,
        fragment_endpoint: Option<Ipv4FragmentDispatch>,
    ) -> Reactor<DpdkDevice> {
        // Create DPDK device for this queue
        let rxq = RxQueue::new(self.port_id, queue_id);
        let txq = TxQueue::new(self.port_id, queue_id);
        let mut device = DpdkDevice::new(rxq, txq, self.pool.clone(), DEFAULT_MTU, MBUF_CAPACITY);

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
        let mut iface = Interface::new(config, &mut device, Instant::from(TokioRuntime.now()));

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
