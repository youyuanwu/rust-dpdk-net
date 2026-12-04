use arrayvec::ArrayVec;
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::time::Instant;
use std::sync::Arc;

use crate::api::rte::eth::EthDev;
use crate::api::rte::mbuf::Mbuf;
use crate::api::rte::pktmbuf::MemPool;
use crate::api::rte::queue::{RxQueue, TxQueue};

use super::arp::ARP_FRAME_SIZE;
use super::{ArpFanout, ArpStats};

/// Default headroom reserved at the front of each mbuf (matches RTE_PKTMBUF_HEADROOM)
pub const DEFAULT_MBUF_HEADROOM: usize = 128;

/// Default data room size for mbufs (2048 bytes of usable space + headroom)
pub const DEFAULT_MBUF_DATA_ROOM_SIZE: usize = 2048 + DEFAULT_MBUF_HEADROOM;

/// Maximum packet overhead: Ethernet (14) + IP (20) + TCP with options (60)
const MAX_PACKET_OVERHEAD: usize = 14 + 20 + 60;

pub struct DpdkRxToken {
    packet: ReceivedPacket,
}

enum ReceivedPacket {
    Network(Mbuf),
    Arp([u8; ARP_FRAME_SIZE]),
}

impl phy::RxToken for DpdkRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        match self.packet {
            ReceivedPacket::Network(mbuf) => f(mbuf.data()),
            ReceivedPacket::Arp(bytes) => f(&bytes),
        }
    }
}

/// More complete implementation with mempool access
pub struct DpdkDevice {
    rxq: RxQueue,
    txq: TxQueue,
    mempool: Arc<MemPool>,
    rx_batch: ArrayVec<Mbuf, 64>,
    tx_batch: ArrayVec<Mbuf, 256>,
    mtu: usize,
    #[allow(dead_code)] // Validated in constructor, stored for debugging/future use
    mbuf_capacity: usize,
    arp_fanout: Option<ArpFanout>,
    prefer_arp: bool,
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
            prefer_arp: true,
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

    pub fn arp_stats(&self) -> Option<ArpStats> {
        self.arp_fanout.as_ref().map(ArpFanout::stats)
    }

    pub(crate) fn supports_active_open(&self) -> crate::api::Result<bool> {
        if self.arp_fanout.is_some() {
            return Ok(false);
        }
        let info = EthDev::new(self.rxq.port_id()).info()?;
        Ok(info.nb_rx_queues == 1)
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

    /// Flush pending TX packets to the hardware.
    ///
    /// This tries to send packets from tx_batch but doesn't spin if the TX ring is full.
    /// Remaining packets stay in tx_batch and will be retried on next call.
    pub(crate) fn flush_tx(&mut self) {
        if !self.tx_batch.is_empty() {
            self.txq.tx(&mut self.tx_batch);
        }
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

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        self.flush_tx();
        if self.tx_batch.is_full() {
            return None;
        }
        self.poll_rx();

        let copied = if self.prefer_arp {
            self.arp_fanout.as_mut().and_then(ArpFanout::receive)
        } else {
            None
        };
        let packet = if let Some(reply) = copied {
            self.prefer_arp = false;
            ReceivedPacket::Arp(reply)
        } else if let Some(mbuf) = self.rx_batch.pop() {
            self.prefer_arp = true;
            if let Some(fanout) = &mut self.arp_fanout {
                fanout.forward(mbuf.data());
            }
            ReceivedPacket::Network(mbuf)
        } else {
            self.prefer_arp = false;
            ReceivedPacket::Arp(self.arp_fanout.as_mut()?.receive()?)
        };
        Some((
            DpdkRxToken { packet },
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
        caps.max_transmission_unit = self.mtu;
        caps.medium = Medium::Ethernet;
        caps
    }
}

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
