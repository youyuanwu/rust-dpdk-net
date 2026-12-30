use arrayvec::ArrayVec;
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, IpProtocol, Ipv4Address, Ipv4Packet,
    TcpPacket, UdpPacket,
};
use std::sync::Arc;
use std::task::{Context, Poll};

use crate::api::rte::eth::EthDev;
use crate::api::rte::mbuf::Mbuf;
use crate::api::rte::pktmbuf::MemPool;
use crate::api::rte::queue::{RxQueue, TxQueue};

use super::arp::ARP_FRAME_SIZE;
use super::ipv4_dispatch::{CompletedFrame, FragmentIngress, is_fragment};
use super::{ArpFanout, ArpStats, Ipv4FragmentDispatch, Ipv4FragmentStats, Ipv4ReassemblyStats};

/// Default headroom reserved at the front of each mbuf (matches RTE_PKTMBUF_HEADROOM)
pub const DEFAULT_MBUF_HEADROOM: usize = 128;

/// Default data room size for mbufs (2048 bytes of usable space + headroom)
pub const DEFAULT_MBUF_DATA_ROOM_SIZE: usize = 2048 + DEFAULT_MBUF_HEADROOM;

/// Maximum packet overhead: Ethernet (14) + IP (20) + TCP with options (60)
const MAX_PACKET_OVERHEAD: usize = 14 + 20 + 60;

/// A received Ethernet frame lent to smoltcp for one consumption.
pub struct DpdkRxToken {
    packet: ReceivedPacket,
}

enum ReceivedPacket {
    Network(Mbuf),
    Arp([u8; ARP_FRAME_SIZE]),
    Reassembled(CompletedFrame),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IngressSource {
    Network,
    Arp,
    Reassembled,
}

impl IngressSource {
    fn next(self) -> Self {
        match self {
            Self::Network => Self::Arp,
            Self::Arp => Self::Reassembled,
            Self::Reassembled => Self::Network,
        }
    }
}

impl phy::RxToken for DpdkRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        match self.packet {
            ReceivedPacket::Network(mbuf) => f(mbuf.data()),
            ReceivedPacket::Arp(bytes) => f(&bytes),
            ReceivedPacket::Reassembled(frame) => f(frame.bytes()),
        }
    }
}

/// More complete implementation with mempool access
pub struct DpdkDevice {
    rxq: RxQueue,
    txq: TxQueue,
    rx_batch: ArrayVec<Mbuf, 64>,
    tx_batch: ArrayVec<Mbuf, 256>,
    mtu: usize,
    #[allow(dead_code)] // Validated in constructor, stored for debugging/future use
    mbuf_capacity: usize,
    arp_fanout: Option<ArpFanout>,
    fragments: Option<FragmentIngress>,
    next_ingress: IngressSource,
    // Rust drops fields in declaration order. All mbufs must go before their pool.
    mempool: Arc<MemPool>,
}

impl DpdkDevice {
    /// Create a new DPDK device for smoltcp.
    ///
    /// # Arguments
    /// * `rxq` - DPDK receive queue
    /// * `txq` - DPDK transmit queue  
    /// * `mempool` - Memory pool for mbuf allocation (wrapped in Arc for sharing)
    /// * `mtu` - Maximum transmission unit (payload size, typically 1500)
    /// * `mbuf_capacity` - Usable capacity of mbufs (data_room_size - headroom)
    ///
    /// # Panics
    /// Panics if MTU + maximum packet overhead exceeds mbuf capacity.
    pub fn new(
        rxq: RxQueue,
        txq: TxQueue,
        mempool: Arc<MemPool>,
        mtu: usize,
        mbuf_capacity: usize,
    ) -> Self {
        assert!(
            mtu + MAX_PACKET_OVERHEAD <= mbuf_capacity,
            "MTU ({}) + max overhead ({}) = {} exceeds mbuf capacity ({})",
            mtu,
            MAX_PACKET_OVERHEAD,
            mtu + MAX_PACKET_OVERHEAD,
            mbuf_capacity
        );
        Self {
            rxq,
            txq,
            mempool,
            rx_batch: ArrayVec::new(),
            tx_batch: ArrayVec::new(),
            mtu,
            mbuf_capacity,
            arp_fanout: None,
            fragments: None,
            next_ingress: IngressSource::Arp,
        }
    }

    /// Attach this RX queue's ARP endpoint before constructing its interface.
    ///
    /// Participating devices must share the same MAC/IP identity.
    pub fn with_arp_fanout(mut self, fanout: ArpFanout) -> crate::Result<Self> {
        if self.arp_fanout.is_some() {
            return Err("An ARP endpoint is already attached to this device".into());
        }
        if fanout.queue_id() != self.rxq.queue_id() {
            return Err("ARP endpoint does not match the device RX queue".into());
        }
        self.arp_fanout = Some(fanout);
        Ok(self)
    }

    /// Return this queue's ARP counters if reply sharing is configured.
    pub fn arp_stats(&self) -> Option<ArpStats> {
        self.arp_fanout.as_ref().map(ArpFanout::stats)
    }

    /// Attach explicit fragment steering. The caller must qualify wire placement
    /// and the RSS mapping; `DpdkApp` does not enable this automatically.
    pub fn with_ipv4_fragment_dispatch(
        mut self,
        dispatch: Ipv4FragmentDispatch,
        mac: EthernetAddress,
        ip: Ipv4Address,
    ) -> crate::api::Result<Self> {
        if self.fragments.is_some() || dispatch.queue_id() != self.rxq.queue_id() {
            return Err(crate::api::Errno::EINVAL);
        }
        let ingress = FragmentIngress::new(dispatch, self.mempool.clone(), mac, ip)?;
        if EthDev::new(self.rxq.port_id()).info()?.nb_rx_queues != ingress.queues() {
            return Err(crate::api::Errno::EINVAL);
        }
        self.fragments = Some(ingress);
        Ok(self)
    }

    /// Snapshot the queue's fragment dispatch counters when dispatch is enabled.
    pub fn ipv4_fragment_stats(&self) -> Option<Ipv4FragmentStats> {
        self.fragments
            .as_ref()
            .map(|ingress| ingress.dispatch.stats())
    }

    /// Snapshot reassembly counters on the queue that owns the fragment table.
    pub fn ipv4_reassembly_stats(&self) -> Option<Ipv4ReassemblyStats> {
        self.fragments.as_ref().and_then(FragmentIngress::stats)
    }

    pub(crate) fn supports_active_open(&self) -> crate::api::Result<bool> {
        if self.arp_fanout.is_some()
            || self
                .fragments
                .as_ref()
                .is_some_and(|ingress| ingress.queues() > 1)
        {
            return Ok(false);
        }
        let info = EthDev::new(self.rxq.port_id()).info()?;
        Ok(info.nb_rx_queues == 1)
    }

    pub(crate) fn tcp_queue(&self) -> (u16, u16) {
        (self.rxq.port_id(), self.rxq.queue_id())
    }

    fn poll_rx(&mut self) {
        // Poll from network only when rx_batch is empty (drain-then-refill pattern).
        // This minimizes DPDK API calls and improves cache locality.
        if self.rx_batch.is_empty() {
            self.rxq.rx(&mut self.rx_batch);

            // pop() must preserve wire order, especially for successive MAC updates.
            self.rx_batch.reverse();
        }
    }

    fn trace_transport_ingress(&self, bytes: &[u8]) {
        if !tracing::enabled!(tracing::Level::TRACE) {
            return;
        }
        let Ok(ethernet) = EthernetFrame::new_checked(bytes) else {
            return;
        };
        if ethernet.ethertype() != EthernetProtocol::Ipv4 {
            return;
        }
        let Ok(ip) = Ipv4Packet::new_checked(ethernet.payload()) else {
            return;
        };
        if ip.more_frags() || ip.frag_offset() != 0 {
            return;
        }
        if ip.next_header() == IpProtocol::Udp {
            if let Ok(udp) = UdpPacket::new_checked(ip.payload()) {
                tracing::trace!(
                    port = self.rxq.port_id(), queue = self.rxq.queue_id(),
                    source = %ip.src_addr(), destination = %ip.dst_addr(),
                    source_port = udp.src_port(), destination_port = udp.dst_port(),
                    payload = udp.payload().len(), "UDP wire ingress"
                );
            }
            return;
        }
        if ip.next_header() != IpProtocol::Tcp {
            return;
        }
        let Ok(tcp) = TcpPacket::new_checked(ip.payload()) else {
            return;
        };
        tracing::trace!(
            port = self.rxq.port_id(), queue = self.rxq.queue_id(),
            source = %ip.src_addr(), destination = %ip.dst_addr(),
            source_port = tcp.src_port(), destination_port = tcp.dst_port(),
            syn = tcp.syn(), ack = tcp.ack(), fin = tcp.fin(), rst = tcp.rst(),
            payload = tcp.payload().len(), "TCP wire ingress"
        );
    }

    fn process_buffered_fragments(&mut self, timestamp: Instant) {
        let Some(ingress) = &mut self.fragments else {
            return;
        };
        // The reversed burst is bounded at 64 packets. Remove fragments in wire
        // order while preserving the order and ownership of ordinary packets.
        for index in (0..self.rx_batch.len()).rev() {
            if is_fragment(self.rx_batch[index].data()) {
                ingress.push(self.rx_batch.remove(index), timestamp);
            }
        }
    }

    /// Flush pending TX packets to the hardware.
    ///
    /// This tries to send packets from tx_batch but doesn't spin if the TX ring is full.
    /// Remaining packets stay in tx_batch and will be retried on next call.
    pub(crate) fn flush_tx(&mut self) {
        if !self.tx_batch.is_empty() {
            self.txq.tx(&mut self.tx_batch);
        }
    }

    pub(crate) fn has_pending_tx(&self) -> bool {
        !self.tx_batch.is_empty()
    }

    pub(crate) fn poll_inboxes(&self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some(arp) = &self.arp_fanout
            && arp.poll_ready(cx).is_ready()
        {
            return Poll::Ready(());
        }
        self.fragments
            .as_ref()
            .map_or(Poll::Pending, |ingress| ingress.dispatch.poll_ready(cx))
    }

    /// A turn can consume an incomplete fragment without delivering a frame
    /// to smoltcp. Count that progress once, and keep retrying buffered TX
    /// because RX interrupts do not signal free TX descriptors.
    pub(crate) fn needs_poll(&mut self) -> bool {
        let consumed_fragment = self
            .fragments
            .as_mut()
            .is_some_and(|ingress| std::mem::take(&mut ingress.consumed));
        consumed_fragment || !self.rx_batch.is_empty() || self.has_pending_tx()
    }

    pub(crate) fn expiry_delay(&self, now: Instant) -> Option<std::time::Duration> {
        self.fragments.as_ref()?.expiry_delay(now)
    }

    pub(crate) fn discard_pending_packets(&mut self) {
        self.rx_batch.clear();
        self.tx_batch.clear();
    }

    /// Inject a packet into the receive path.
    ///
    /// This is useful for pre-populating the ARP cache by injecting
    /// a fake ARP reply before the device starts processing real traffic.
    ///
    /// # Arguments
    /// * `data` - The raw Ethernet frame to inject
    ///
    /// # Returns
    /// `true` if the packet was injected successfully, `false` if there's no space
    pub fn inject_rx_packet(&mut self, data: &[u8]) -> bool {
        if self.rx_batch.len() >= self.rx_batch.capacity() {
            return false;
        }

        // Allocate mbuf from mempool and copy data
        if let Some(mut mbuf) = self.mempool.try_alloc()
            && mbuf.copy_from_slice(data)
        {
            self.rx_batch.push(mbuf);
            return true;
        }
        false
    }
}

impl Device for DpdkDevice {
    type RxToken<'a>
        = DpdkRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = DpdkTxTokenWithPool<'a>
    where
        Self: 'a;

    fn receive(&mut self, timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if let Some(ingress) = &mut self.fragments {
            ingress.maintain(timestamp);
        }
        self.flush_tx();
        if self.tx_batch.is_full() {
            if self.fragments.is_some() {
                // At most one burst is admitted. Retained ordinary packets
                // prevent refilling until local TX and delivery resume.
                self.poll_rx();
                self.process_buffered_fragments(timestamp);
            }
            return None;
        }
        self.poll_rx();

        // Each call attempts each source once. Consuming an incomplete fragment
        // cannot turn into an unbounded drain loop or starve copied ingress.
        let start = self.next_ingress;
        let packet = loop {
            let source = self.next_ingress;
            self.next_ingress = source.next();
            let packet = match source {
                IngressSource::Network => {
                    if let Some(mbuf) = self.rx_batch.pop() {
                        self.trace_transport_ingress(mbuf.data());
                        if let Some(ingress) = &mut self.fragments
                            && is_fragment(mbuf.data())
                        {
                            ingress.push(mbuf, timestamp);
                            None
                        } else {
                            if let Some(fanout) = &mut self.arp_fanout {
                                fanout.forward(mbuf.data());
                            }
                            Some(ReceivedPacket::Network(mbuf))
                        }
                    } else {
                        None
                    }
                }
                IngressSource::Arp => self
                    .arp_fanout
                    .as_mut()
                    .and_then(ArpFanout::receive)
                    .map(ReceivedPacket::Arp),
                IngressSource::Reassembled => self
                    .fragments
                    .as_mut()
                    .and_then(|ingress| ingress.dispatch.receive())
                    .map(ReceivedPacket::Reassembled),
            };
            if packet.is_some() || self.next_ingress == start {
                break packet;
            }
        };
        Some((
            DpdkRxToken { packet: packet? },
            DpdkTxTokenWithPool {
                mempool: &self.mempool,
                tx_batch: &mut self.tx_batch,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.tx_batch.len() < self.tx_batch.capacity() {
            Some(DpdkTxTokenWithPool {
                mempool: &self.mempool,
                tx_batch: &mut self.tx_batch,
            })
        } else {
            // TX batch is full - try to flush to hardware.
            // With a 256-packet batch and 1024-descriptor TX ring, this should
            // rarely fail unless under extreme load.
            self.flush_tx();
            if self.tx_batch.len() < self.tx_batch.capacity() {
                Some(DpdkTxTokenWithPool {
                    mempool: &self.mempool,
                    tx_batch: &mut self.tx_batch,
                })
            } else {
                // Hardware TX ring is full - caller will have to wait
                None
            }
        }
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.max_transmission_unit = self.mtu + EthernetFrame::<&[u8]>::header_len();
        caps.medium = Medium::Ethernet;
        caps
    }
}

/// Transmit token that obtains packet storage from the device's mbuf pool.
pub struct DpdkTxTokenWithPool<'a> {
    mempool: &'a MemPool,
    tx_batch: &'a mut ArrayVec<Mbuf, 256>,
}

impl<'a> phy::TxToken for DpdkTxTokenWithPool<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        // Allocate mbuf from mempool
        if let Some(mut mbuf) = self.mempool.try_alloc() {
            unsafe {
                mbuf.extend(len);
            }

            // Let smoltcp write directly to the mbuf
            let result = f(mbuf.data_mut());

            // Add to tx batch (will be flushed later)
            // Safety: transmit() only returns a token when tx_batch has space
            self.tx_batch
                .try_push(mbuf)
                .expect("tx_batch should have space (checked in transmit())");

            result
        } else {
            // Fallback if allocation fails - packet data is lost
            let mut buffer = vec![0u8; len];
            f(&mut buffer)
        }
    }
}
