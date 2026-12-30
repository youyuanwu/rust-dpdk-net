//! Explicit IPv4/TCP steering and bounded delivery of reassembled frames.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use dpdk_net_sys::ffi;
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, EthernetFrame, EthernetProtocol, Ipv4Address, Ipv4Packet, TcpPacket,
};

use crate::api::Errno;
use crate::api::rte::{mbuf::Mbuf, pktmbuf::MemPool};

use super::inbox::{self, Receiver, Sender, TryRecvError, TrySendError};
use super::{Ipv4Reassembler, Ipv4ReassemblyConfig, Ipv4ReassemblyError, Ipv4ReassemblyStats};

/// Immutable ordinary Toeplitz IPv4 transport mapping; not NIC qualification.
pub struct Ipv4TransportRss {
    key: [u32; 10],
    reta: Box<[u16]>,
    queues: u16,
}

/// IPv4/TCP mapping used by fragment dispatch.
pub type Ipv4TcpRss = Ipv4TransportRss;

impl Ipv4TransportRss {
    /// Only the ordinary, nonsymmetric 40-byte-key profile is supported.
    pub fn new(key: &[u8], reta: Vec<u16>, queues: u16) -> crate::api::Result<Self> {
        if key.len() != 40
            || queues == 0
            || !reta.len().is_power_of_two()
            || reta.len() > usize::from(u16::MAX)
            || reta.iter().any(|queue| *queue >= queues)
        {
            return Err(Errno::EINVAL);
        }
        let mut words = [0; 10];
        for (word, bytes) in words.iter_mut().zip(key.as_chunks::<4>().0) {
            *word = u32::from_ne_bytes(*bytes);
        }
        Ok(Self {
            key: words,
            reta: reta.into_boxed_slice(),
            queues,
        })
    }

    /// Number of RX queues configured for this mapping.
    pub fn queues(&self) -> u16 {
        self.queues
    }

    /// Map an IPv4 source/destination address and port tuple to its receive queue.
    pub fn queue(
        &self,
        source: Ipv4Address,
        destination: Ipv4Address,
        source_port: u16,
        destination_port: u16,
    ) -> u16 {
        let mut tuple = [
            u32::from_be_bytes(source.octets()),
            u32::from_be_bytes(destination.octets()),
            (u32::from(source_port) << 16) | u32::from(destination_port),
        ];
        let hash = unsafe { ffi::rust_softrss(tuple.as_mut_ptr(), 3, self.key.as_ptr().cast()) };
        self.reta[hash as usize & (self.reta.len() - 1)]
    }
}

/// Limits for reassembling IPv4 fragments and dispatching completed TCP frames.
#[derive(Clone, Copy, Debug)]
pub struct Ipv4FragmentConfig {
    /// Limits applied by the reassembly owner on queue zero.
    pub reassembly: Ipv4ReassemblyConfig,
    /// Entries per worker, including worker zero. Must be between 1 and 64.
    pub inbox_capacity: usize,
    /// Global frame-allocation budget, held until an RX token is consumed/dropped.
    pub max_completed_bytes: usize,
}

/// Queue-local counts of completed frame delivery and fragment processing failures.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ipv4FragmentStats {
    /// Completed frames enqueued for another worker.
    pub forwarded: u64,
    /// Completed frames enqueued for the reassembly worker itself.
    pub local: u64,
    /// Completed frames dequeued for local processing.
    pub received: u64,
    /// Completed frames dropped because the destination inbox was full.
    pub overflow: u64,
    /// Completed frames dropped because the shared allocation budget was exhausted.
    pub byte_limit: u64,
    /// Endpoint abandonment observations, reported once per endpoint.
    pub disconnected: u64,
    /// Frames dropped because the destination worker disconnected.
    pub disconnected_drops: u64,
    /// Fragments received outside the designated reassembly queue.
    pub placement_errors: u64,
    /// Reassembly errors reported by the owner.
    pub rejected: u64,
}

pub(crate) struct CompletedFrame {
    bytes: Vec<u8>,
    used: Arc<AtomicUsize>,
}

impl CompletedFrame {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl Drop for CompletedFrame {
    fn drop(&mut self) {
        let bytes = std::mem::take(&mut self.bytes);
        let charge = bytes.capacity();
        drop(bytes);
        self.used.fetch_sub(charge, Ordering::AcqRel);
    }
}

enum Endpoint {
    Sender {
        senders: Vec<Sender<CompletedFrame>>,
        local: VecDeque<CompletedFrame>,
    },
    Receiver(Receiver<CompletedFrame>),
}

/// One queue's explicit fragment-dispatch endpoint.
///
/// The caller must establish that fragments reach queue zero and ordinary TCP
/// follows `rss`. No production `DpdkApp` option enables this unqualified path.
pub struct Ipv4FragmentDispatch {
    queue: u16,
    rss: Arc<Ipv4TcpRss>,
    config: Ipv4FragmentConfig,
    used: Arc<AtomicUsize>,
    endpoint: Endpoint,
    stats: Ipv4FragmentStats,
}

impl Ipv4FragmentDispatch {
    /// Create one endpoint per RSS queue in queue ID order. Queue zero owns reassembly.
    pub fn new(rss: Arc<Ipv4TcpRss>, config: Ipv4FragmentConfig) -> crate::api::Result<Vec<Self>> {
        config.reassembly.validate()?;
        if !(1..=64).contains(&config.inbox_capacity) || config.max_completed_bytes == 0 {
            return Err(Errno::EINVAL);
        }
        let used = Arc::new(AtomicUsize::new(0));
        let mut senders = Vec::new();
        let mut endpoints = Vec::new();
        let mut local = VecDeque::new();
        local
            .try_reserve_exact(config.inbox_capacity)
            .map_err(|_| Errno::ENOMEM)?;
        for queue in 1..rss.queues {
            let (sender, receiver) = inbox::channel(config.inbox_capacity);
            senders.push(sender);
            endpoints.push(Self {
                queue,
                rss: rss.clone(),
                config,
                used: used.clone(),
                endpoint: Endpoint::Receiver(receiver),
                stats: Ipv4FragmentStats::default(),
            });
        }
        endpoints.insert(
            0,
            Self {
                queue: 0,
                rss,
                config,
                used,
                endpoint: Endpoint::Sender { senders, local },
                stats: Ipv4FragmentStats::default(),
            },
        );
        Ok(endpoints)
    }

    /// Return this endpoint's RX queue ID.
    pub fn queue_id(&self) -> u16 {
        self.queue
    }

    /// Return a snapshot of this endpoint's dispatch counters.
    pub fn stats(&self) -> Ipv4FragmentStats {
        self.stats
    }

    fn dispatch(&mut self, bytes: Vec<u8>) {
        self.reap_disconnected();
        let ip = Ipv4Packet::new_unchecked(&bytes[14..]);
        let tcp = TcpPacket::new_unchecked(ip.payload());
        let queue = self
            .rss
            .queue(ip.src_addr(), ip.dst_addr(), tcp.src_port(), tcp.dst_port());
        let Endpoint::Sender { senders, local } = &mut self.endpoint else {
            unreachable!("Only the reassembly owner dispatches completed frames");
        };
        if queue == 0 && local.len() == self.config.inbox_capacity {
            Self::report(&mut self.stats.overflow, self.queue, "local inbox full");
            return;
        }
        if queue != 0 && senders[usize::from(queue - 1)].is_disconnected() {
            Self::report(
                &mut self.stats.disconnected_drops,
                queue,
                "recipient disconnected",
            );
            return;
        }
        let charge = bytes.capacity();
        if self
            .used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(charge)
                    .filter(|total| *total <= self.config.max_completed_bytes)
            })
            .is_err()
        {
            Self::report(
                &mut self.stats.byte_limit,
                queue,
                "completed-frame byte limit",
            );
            return;
        }
        let frame = CompletedFrame {
            bytes,
            used: self.used.clone(),
        };
        if queue == 0 {
            local.push_back(frame);
            self.stats.local += 1;
        } else {
            match senders[usize::from(queue - 1)].try_send(frame) {
                Ok(()) => self.stats.forwarded += 1,
                Err(TrySendError::Full(_)) => {
                    Self::report(&mut self.stats.overflow, queue, "recipient inbox full");
                }
                Err(TrySendError::Disconnected(_)) => {
                    Self::report(
                        &mut self.stats.disconnected_drops,
                        queue,
                        "recipient disconnected",
                    );
                }
            }
        }
    }

    fn reap_disconnected(&mut self) {
        if let Endpoint::Sender { senders, .. } = &mut self.endpoint {
            for (index, sender) in senders.iter_mut().enumerate() {
                if sender.reap_disconnected() {
                    Self::report(
                        &mut self.stats.disconnected,
                        index as u16 + 1,
                        "recipient disconnected",
                    );
                }
            }
        }
    }

    pub(super) fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<()> {
        match &self.endpoint {
            Endpoint::Sender { local, .. } if !local.is_empty() => Poll::Ready(()),
            Endpoint::Sender { .. } => Poll::Pending,
            Endpoint::Receiver(inbox) => inbox.poll_ready(cx),
        }
    }

    pub(crate) fn receive(&mut self) -> Option<CompletedFrame> {
        let frame = match &mut self.endpoint {
            Endpoint::Sender { local, .. } => local.pop_front(),
            Endpoint::Receiver(receiver) => match receiver.try_recv() {
                Ok(frame) => Some(frame),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Self::report(
                        &mut self.stats.disconnected,
                        self.queue,
                        "reassembly producer disconnected",
                    );
                    None
                }
            },
        };
        if frame.is_some() {
            self.stats.received += 1;
        }
        frame
    }

    fn report(count: &mut u64, queue: u16, reason: &str) {
        *count += 1;
        if count.is_power_of_two() {
            tracing::warn!(
                queue,
                count = *count,
                reason,
                "IPv4 fragment delivery dropped"
            );
        }
    }
}

pub(crate) fn is_fragment(bytes: &[u8]) -> bool {
    let Ok(frame) = EthernetFrame::new_checked(bytes) else {
        return false;
    };
    frame.ethertype() == EthernetProtocol::Ipv4
        && frame.payload().len() >= 8
        && u16::from_be_bytes([frame.payload()[6], frame.payload()[7]]) & 0x3fff != 0
}

pub(crate) struct FragmentIngress {
    pub(crate) dispatch: Ipv4FragmentDispatch,
    assembler: Option<Ipv4Reassembler>,
    pub(crate) consumed: bool,
}

impl FragmentIngress {
    pub(crate) fn new(
        dispatch: Ipv4FragmentDispatch,
        pool: Arc<MemPool>,
        mac: EthernetAddress,
        ip: Ipv4Address,
    ) -> crate::api::Result<Self> {
        let assembler = if dispatch.queue == 0 {
            Some(Ipv4Reassembler::new(
                pool,
                mac,
                ip,
                dispatch.config.reassembly,
            )?)
        } else {
            None
        };
        Ok(Self {
            dispatch,
            assembler,
            consumed: false,
        })
    }

    pub(crate) fn stats(&self) -> Option<Ipv4ReassemblyStats> {
        self.assembler.as_ref().map(Ipv4Reassembler::stats)
    }

    pub(crate) fn queues(&self) -> u16 {
        self.dispatch.rss.queues
    }

    pub(crate) fn expiry_delay(&self, now: Instant) -> Option<std::time::Duration> {
        let expiry = self.assembler.as_ref()?.next_expiry_ms()?;
        let now = u64::try_from(now.total_millis()).expect("Negative reactor timestamp");
        Some(std::time::Duration::from_millis(expiry.saturating_sub(now)))
    }

    pub(crate) fn maintain(&mut self, timestamp: Instant) {
        self.dispatch.reap_disconnected();
        if let Some(assembler) = &mut self.assembler {
            let result = u64::try_from(timestamp.total_millis())
                .map_err(|_| Ipv4ReassemblyError::InvalidTimestamp)
                .and_then(|now| assembler.expire(now));
            if let Err(error) = result {
                self.reject(error);
            }
        }
    }

    pub(crate) fn push(&mut self, packet: Mbuf, timestamp: Instant) {
        self.consumed = true;
        let Some(assembler) = &mut self.assembler else {
            Ipv4FragmentDispatch::report(
                &mut self.dispatch.stats.placement_errors,
                self.dispatch.queue,
                "wire fragment outside queue zero",
            );
            return;
        };
        let result = u64::try_from(timestamp.total_millis())
            .map_err(|_| Ipv4ReassemblyError::InvalidTimestamp)
            .and_then(|now| assembler.push(packet, now));
        match result {
            Ok(Some(bytes)) => self.dispatch.dispatch(bytes),
            Ok(None) => {}
            Err(error) => self.reject(error),
        }
    }

    fn reject(&mut self, error: Ipv4ReassemblyError) {
        self.dispatch.stats.rejected += 1;
        if self.dispatch.stats.rejected.is_power_of_two() {
            tracing::warn!(
                queue = self.dispatch.queue,
                count = self.dispatch.stats.rejected,
                %error,
                "IPv4 fragment reassembly rejected input or maintenance"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::rte::eth::RSS_KEY_40;
    use smoltcp::wire::IpProtocol;

    fn rss(reta: Vec<u16>, queues: u16) -> Arc<Ipv4TcpRss> {
        Arc::new(Ipv4TcpRss::new(&RSS_KEY_40, reta, queues).unwrap())
    }

    fn config(bytes: usize) -> Ipv4FragmentConfig {
        Ipv4FragmentConfig {
            reassembly: Ipv4ReassemblyConfig {
                max_datagrams: 4,
                max_fragments: 4,
                max_packet_len: 4096,
                max_retained_bytes: 65536,
                reserve_mbufs: 4,
                timeout_ms: 100,
            },
            inbox_capacity: 1,
            max_completed_bytes: bytes,
        }
    }

    fn frame(port: u16) -> Vec<u8> {
        let mut bytes = vec![0; 54];
        let mut ethernet = EthernetFrame::new_unchecked(&mut bytes);
        ethernet.set_ethertype(EthernetProtocol::Ipv4);
        let mut ip = Ipv4Packet::new_unchecked(ethernet.payload_mut());
        ip.set_version(4);
        ip.set_header_len(20);
        ip.set_total_len(40);
        ip.set_src_addr(Ipv4Address::new(10, 77, 0, 2));
        ip.set_dst_addr(Ipv4Address::new(10, 77, 0, 1));
        ip.set_next_header(IpProtocol::Tcp);
        let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
        tcp.set_header_len(20);
        tcp.set_src_port(port);
        tcp.set_dst_port(8080);
        bytes
    }

    #[test]
    fn rss_validates_profile_and_matches_independent_tuple_vectors() {
        let mut reta = vec![0; 128];
        // Published IPv4/TCP vector hashes to 0x51ccc178, RETA index 120.
        reta[120] = 1;
        let mapping = rss(reta, 2);
        assert_eq!(
            mapping.queue(
                Ipv4Address::new(66, 9, 149, 187),
                Ipv4Address::new(161, 142, 100, 80),
                2794,
                1766,
            ),
            1
        );
        for (key, reta, queues) in [
            (&RSS_KEY_40[..36], vec![0, 1], 2),
            (&RSS_KEY_40[..], vec![], 2),
            (&RSS_KEY_40[..], vec![0, 1, 0], 2),
            (&RSS_KEY_40[..], vec![0, 2], 2),
            (&RSS_KEY_40[..], vec![0], 0),
        ] {
            assert!(Ipv4TcpRss::new(key, reta, queues).is_err());
        }
    }

    #[test]
    fn full_or_disconnected_inboxes_do_not_redirect_or_block_other_workers() {
        let mut endpoints =
            Ipv4FragmentDispatch::new(rss(vec![0, 1, 2, 1], 3), config(4096)).unwrap();
        let mut two = endpoints.pop().unwrap();
        let mut one = endpoints.pop().unwrap();
        let mut zero = endpoints.pop().unwrap();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        zero.dispatch(frame(50009));
        assert!(one.poll_ready(&mut cx).is_ready());
        assert!(two.poll_ready(&mut cx).is_pending());
        zero.dispatch(frame(50009));
        assert_eq!(zero.stats().overflow, 1);
        zero.dispatch(frame(50008));
        zero.dispatch(frame(50000));
        assert!(one.receive().is_some());
        assert!(one.poll_ready(&mut cx).is_pending());
        assert!(one.receive().is_none());
        assert!(two.receive().is_some());
        assert!(zero.receive().is_some());
        assert_eq!(zero.used.load(Ordering::Acquire), 0);
        drop(one);
        zero.dispatch(frame(50009));
        assert_eq!(zero.stats().disconnected, 1);
        assert!(two.receive().is_none());
        zero.dispatch(frame(50008));
        assert!(two.receive().is_some());
        drop(zero);
        assert!(two.receive().is_none());
        assert_eq!(two.stats().disconnected, 1);
    }

    #[test]
    fn completed_byte_budget_covers_popped_frames_until_their_tokens_drop() {
        let mut endpoints = Ipv4FragmentDispatch::new(rss(vec![0, 1], 2), config(54)).unwrap();
        let mut one = endpoints.pop().unwrap();
        let mut zero = endpoints.pop().unwrap();
        zero.dispatch(frame(50009));
        let held = one.receive().unwrap();
        zero.dispatch(frame(50000));
        assert_eq!(zero.stats().byte_limit, 1);
        assert!(zero.receive().is_none());
        drop(held);
        zero.dispatch(frame(50000));
        let used = zero.used.clone();
        drop(zero);
        assert_eq!(used.load(Ordering::Acquire), 0);
    }

    #[test]
    fn abandoned_inbox_releases_queued_bytes_for_other_workers() {
        let mut endpoints =
            Ipv4FragmentDispatch::new(rss(vec![0, 1, 2, 1], 3), config(54)).unwrap();
        let mut two = endpoints.pop().unwrap();
        let one = endpoints.pop().unwrap();
        let mut zero = endpoints.pop().unwrap();
        zero.dispatch(frame(50009));
        drop(one);
        zero.dispatch(frame(50008));
        assert!(two.receive().is_some());
        assert_eq!(zero.used.load(Ordering::Acquire), 0);
    }
}
