//! DpdkApp builder and runner.

use crate::context::WorkerContext;
use runner::AppRunner;
use smoltcp::wire::Ipv4Address;
use std::future::Future;

mod coordination;
mod device;
mod network;
mod runner;
mod worker;

pub use dpdk_net::runtime::PollMode;

/// RX queue expected to receive wire ARP replies. Does not configure NIC steering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ArpQueue {
    /// Queue zero (default).
    #[default]
    First,
    /// Highest configured RX queue ID.
    Last,
    /// Explicit RX queue ID, not an EAL lcore ID.
    Index(u16),
}

impl ArpQueue {
    fn resolve(self, queues: u16) -> dpdk_net::Result<u16> {
        let id = match self {
            Self::First => 0,
            Self::Last => queues.checked_sub(1).ok_or("No RX queues for ARP")?,
            Self::Index(id) => id,
        };
        if id >= queues {
            return Err(format!("ARP queue {id} outside configured RX queues 0..{queues}").into());
        }
        Ok(id)
    }
}

enum TcpRssProfile {
    Virtio,
    NetvscMana(u16),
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
    tcp_active_open_rss: Option<TcpRssProfile>,
    enable_time: bool,
    udp_client_rss: bool,
    poll_mode: PollMode,
    arp_queue: ArpQueue,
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
            tcp_active_open_rss: None,
            enable_time: false,
            udp_client_rss: false,
            poll_mode: PollMode::Busy,
            arp_queue: ArpQueue::First,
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

    /// Select the sole ARP reply producer (default: queue zero).
    /// Replies on other queues are processed locally but not distributed.
    pub fn arp_queue(mut self, queue: ArpQueue) -> Self {
        self.arp_queue = queue;
        self
    }

    /// Opt in to IPv4 TCP active opens on the qualified QEMU/virtio RSS profile.
    ///
    /// Requires QEMU in-process RSS, no overriding receive rules, and stable
    /// configuration. Unsupported/unreadable profiles fail before worker launch.
    /// Single-queue operation needs no RSS policy and keeps its existing behavior.
    pub fn tcp_active_open_rss(mut self) -> Self {
        self.tcp_active_open_rss = Some(TcpRssProfile::Virtio);
        self
    }

    /// Select the two-queue NetVSC/MANA active-open profile for IPv4 TCP.
    /// Supply the associated MANA VF port ID, not the synthetic NetVSC port.
    /// Configure ARP placement separately with [`Self::arp_queue`].
    pub fn netvsc_mana_tcp_rss(mut self, vf: u16) -> Self {
        self.tcp_active_open_rss = Some(TcpRssProfile::NetvscMana(vf));
        self
    }

    /// Enable Tokio timers for application tasks on busy-polling workers.
    /// Interrupt and adaptive workers already have timers enabled.
    pub fn enable_time(mut self) -> Self {
        self.enable_time = true;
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
    /// - The calling thread is not the EAL main lcore
    /// - IP address is not set
    /// - Gateway is not set
    /// - No lcores are available
    /// - The selected ARP queue is outside the configured RX queue range
    /// - Ethernet device configuration fails
    pub fn run<F, Fut>(self, server: F)
    where
        F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        AppRunner::new(self)
            .and_then(|runner| runner.run(server))
            .expect("DPDK application failed");
    }
}

#[cfg(test)]
mod tests;
