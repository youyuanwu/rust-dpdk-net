//! Bounded distribution of received ARP replies from one configured RX queue.

use super::inbox::{self, Receiver, Sender, TryRecvError, TrySendError};
use smoltcp::wire::{ArpOperation, ArpPacket, ArpRepr, EthernetFrame, EthernetProtocol};
use std::task::{Context, Poll};

/// Maximum pending replies per receiving worker.
pub const ARP_INBOX_CAPACITY: usize = 64;
pub(crate) const ARP_FRAME_SIZE: usize = 42;

/// Queue-local transport counters, not counts of accepted neighbor updates.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArpStats {
    /// ARP reply copies successfully enqueued for other workers.
    pub forwarded: u64,
    /// Forwarded replies taken from this worker's inbox.
    pub received: u64,
    /// Reply copies dropped because a destination inbox was full.
    pub overflow: u64,
    /// Reply copies dropped because a destination worker disconnected.
    pub disconnected: u64,
    /// Wire ARP frames received on a queue other than the configured producer.
    pub unexpected_queue: u64,
}

enum Endpoint {
    Sender(Vec<(u16, Sender<[u8; ARP_FRAME_SIZE]>)>),
    Receiver(Receiver<[u8; ARP_FRAME_SIZE]>),
}

/// One queue's endpoint in a single-producer ARP-reply fan-out.
///
/// Each device must use the same local MAC/IP identity. Wire ARP must reach
/// the producer; unexpected placement is reported but still processed locally.
/// Full or disconnected destinations lose only their new copy, with reporting.
pub struct ArpFanout {
    queue_id: u16,
    producer_id: u16,
    endpoint: Endpoint,
    stats: ArpStats,
}

impl ArpFanout {
    /// Create endpoints in the supplied order with queue zero as the producer.
    pub fn new(queue_ids: &[u16]) -> crate::Result<Vec<Self>> {
        Self::with_producer(queue_ids, 0)
    }

    /// Create endpoints in the supplied order. The producer must occur exactly
    /// once among at least two distinct queues. This does not steer NIC traffic.
    pub fn with_producer(queue_ids: &[u16], producer_id: u16) -> crate::Result<Vec<Self>> {
        if queue_ids.len() < 2 {
            return Err("ARP fan-out needs at least two queues".into());
        }
        let producer = queue_ids
            .iter()
            .position(|&id| id == producer_id)
            .ok_or_else(|| format!("Missing ARP producer queue {producer_id}"))?;
        for (index, queue) in queue_ids.iter().enumerate() {
            if queue_ids[..index].contains(queue) {
                return Err(format!("Duplicate ARP queue ID: {queue}").into());
            }
        }

        let mut senders = Vec::with_capacity(queue_ids.len() - 1);
        let mut endpoints = Vec::with_capacity(queue_ids.len());
        for &queue_id in queue_ids {
            if queue_id == producer_id {
                continue;
            }
            let (sender, receiver) = inbox::channel(ARP_INBOX_CAPACITY);
            senders.push((queue_id, sender));
            endpoints.push(Self {
                queue_id,
                producer_id,
                endpoint: Endpoint::Receiver(receiver),
                stats: ArpStats::default(),
            });
        }
        endpoints.insert(
            producer,
            Self {
                queue_id: producer_id,
                producer_id,
                endpoint: Endpoint::Sender(senders),
                stats: ArpStats::default(),
            },
        );
        Ok(endpoints)
    }

    /// Return the RX queue served by this fan-out endpoint.
    pub fn queue_id(&self) -> u16 {
        self.queue_id
    }

    /// Snapshot the counters for this queue, not the entire port.
    pub fn stats(&self) -> ArpStats {
        self.stats
    }

    pub(super) fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<()> {
        match &self.endpoint {
            Endpoint::Sender(_) => Poll::Pending,
            Endpoint::Receiver(inbox) => inbox.poll_ready(cx),
        }
    }

    pub(crate) fn forward(&mut self, bytes: &[u8]) {
        let Ok(frame) = EthernetFrame::new_checked(bytes) else {
            return;
        };
        if frame.ethertype() != EthernetProtocol::Arp {
            return;
        }
        let packet = ArpPacket::new_checked(frame.payload());
        tracing::debug!(
            queue_id = self.queue_id,
            operation = ?packet.as_ref().map(|arp| arp.operation()),
            "Wire ARP received"
        );
        let Endpoint::Sender(senders) = &mut self.endpoint else {
            self.stats.unexpected_queue += 1;
            if self.stats.unexpected_queue.is_power_of_two() {
                tracing::warn!(
                    queue_id = self.queue_id,
                    expected_queue = self.producer_id,
                    count = self.stats.unexpected_queue,
                    "Wire ARP arrived outside the producer queue; processing locally without fan-out"
                );
            }
            return;
        };
        let Ok(packet) = packet else {
            return;
        };
        if !matches!(
            ArpRepr::parse(&packet),
            Ok(ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Reply,
                ..
            })
        ) {
            return;
        }
        let mut reply = [0; ARP_FRAME_SIZE];
        reply.copy_from_slice(&bytes[..ARP_FRAME_SIZE]);
        for (queue_id, sender) in senders {
            let (dropped, message) = match sender.try_send(reply) {
                Ok(()) => {
                    self.stats.forwarded += 1;
                    continue;
                }
                Err(TrySendError::Disconnected(_)) => (
                    &mut self.stats.disconnected,
                    "ARP recipient disconnected; dropping its reply copy",
                ),
                Err(TrySendError::Full(_)) => (
                    &mut self.stats.overflow,
                    "ARP inbox full; dropping newest copy and leaving discovery to retry",
                ),
            };
            *dropped += 1;
            if dropped.is_power_of_two() {
                tracing::warn!(queue_id, dropped = *dropped, "{message}");
            }
        }
    }

    pub(crate) fn receive(&mut self) -> Option<[u8; ARP_FRAME_SIZE]> {
        let Endpoint::Receiver(receiver) = &mut self.endpoint else {
            return None;
        };
        match receiver.try_recv() {
            Ok(reply) => {
                self.stats.received += 1;
                Some(reply)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.stats.disconnected += 1;
                tracing::warn!(
                    queue_id = self.queue_id,
                    producer_id = self.producer_id,
                    "ARP producer disconnected; new neighbor resolution needs its return"
                );
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::wire::{EthernetAddress, Ipv4Address};

    fn reply(last_octet: u8) -> [u8; ARP_FRAME_SIZE] {
        let mut bytes = [0; ARP_FRAME_SIZE];
        let mut frame = EthernetFrame::new_unchecked(&mut bytes[..]);
        frame.set_src_addr(EthernetAddress([2, 0, 0, 0, 0, 1]));
        frame.set_dst_addr(EthernetAddress([2, 0, 0, 0, 0, 2]));
        frame.set_ethertype(EthernetProtocol::Arp);
        ArpRepr::EthernetIpv4 {
            operation: ArpOperation::Reply,
            source_hardware_addr: frame.src_addr(),
            source_protocol_addr: Ipv4Address::new(192, 0, 2, last_octet),
            target_hardware_addr: frame.dst_addr(),
            target_protocol_addr: Ipv4Address::new(192, 0, 2, 2),
        }
        .emit(&mut ArpPacket::new_unchecked(frame.payload_mut()));
        bytes
    }

    #[test]
    fn validates_membership_and_distributes_only_actual_replies() -> crate::Result<()> {
        for queues in [&[][..], &[0], &[1, 2], &[0, 1, 1]] {
            assert!(ArpFanout::new(queues).is_err());
        }
        let mut endpoints = ArpFanout::new(&[7, 0, 2])?;
        let mut second = endpoints.pop().unwrap();
        let mut sender = endpoints.pop().unwrap();
        let mut first = endpoints.pop().unwrap();
        let mut request = reply(1);
        request[21] = 1;
        sender.forward(&request);
        sender.forward(&reply(1)[..30]);
        let mut malformed = reply(1);
        malformed[18] = 5;
        sender.forward(&malformed);
        assert!(first.receive().is_none());
        for sequence in 1..=3 {
            let mut padded = reply(sequence).to_vec();
            padded.resize(60, 0xff);
            sender.forward(&padded);
        }
        for sequence in 1..=3 {
            assert_eq!(first.receive(), Some(reply(sequence)));
            assert_eq!(second.receive(), Some(reply(sequence)));
        }
        assert!(first.receive().is_none());
        assert!(second.receive().is_none());
        Ok(())
    }

    #[test]
    fn selected_producer_preserves_queue_order_and_reaches_zero() -> crate::Result<()> {
        assert!(ArpFanout::with_producer(&[0, 1], 2).is_err());
        assert!(ArpFanout::with_producer(&[0, 1, 1], 1).is_err());
        let mut endpoints = ArpFanout::with_producer(&[7, 2, 0], 2)?;
        assert_eq!(
            endpoints
                .iter()
                .map(ArpFanout::queue_id)
                .collect::<Vec<_>>(),
            [7, 2, 0]
        );
        endpoints[2].forward(&reply(1));
        assert_eq!(endpoints[2].stats().unexpected_queue, 1);
        assert!(endpoints[0].receive().is_none());
        endpoints[1].forward(&reply(2));
        assert_eq!(endpoints[0].receive(), Some(reply(2)));
        assert_eq!(endpoints[2].receive(), Some(reply(2)));
        assert!(endpoints[1].receive().is_none());
        Ok(())
    }

    #[test]
    fn forwarded_reply_wakes_only_the_waiting_inbox() -> crate::Result<()> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Wake, Waker};

        struct Count(AtomicUsize);
        impl Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let mut endpoints = ArpFanout::new(&[0, 7, 2])?;
        let mut other = endpoints.pop().unwrap();
        let mut waiting = endpoints.pop().unwrap();
        let mut sender = endpoints.pop().unwrap();
        let count = Arc::new(Count(0.into()));
        let waker = Waker::from(count.clone());
        let mut cx = Context::from_waker(&waker);

        for sequence in 1..=2 {
            assert!(waiting.poll_ready(&mut cx).is_pending());
            sender.forward(&reply(sequence));
            assert_eq!(count.0.load(Ordering::Relaxed), usize::from(sequence));
            assert_eq!(waiting.receive(), Some(reply(sequence)));
        }
        // The other queue received both messages before it tried to park.
        assert!(other.poll_ready(&mut cx).is_ready());
        assert_eq!(other.receive(), Some(reply(1)));
        assert_eq!(other.receive(), Some(reply(2)));
        Ok(())
    }

    #[test]
    fn a_full_destination_does_not_block_others_or_prevent_recovery() -> crate::Result<()> {
        let mut endpoints = ArpFanout::new(&[0, 1, 2])?;
        let mut fast = endpoints.pop().unwrap();
        let mut slow = endpoints.pop().unwrap();
        let mut sender = endpoints.pop().unwrap();
        for _ in 0..ARP_INBOX_CAPACITY {
            sender.forward(&reply(1));
            assert_eq!(fast.receive(), Some(reply(1)));
        }
        sender.forward(&reply(3));
        assert_eq!(sender.stats().overflow, 1);
        assert_eq!(fast.receive(), Some(reply(3)));
        for _ in 0..ARP_INBOX_CAPACITY {
            assert_eq!(slow.receive(), Some(reply(1)));
        }
        assert!(slow.receive().is_none(), "The newest copy must be dropped");
        sender.forward(&reply(4));
        assert_eq!(slow.receive(), Some(reply(4)));
        assert_eq!(fast.receive(), Some(reply(4)));
        drop(slow);
        sender.forward(&reply(5));
        assert_eq!(sender.stats().disconnected, 1);
        assert_eq!(fast.receive(), Some(reply(5)));
        drop(sender);
        assert!(fast.receive().is_none());
        assert_eq!(fast.stats().disconnected, 1);
        Ok(())
    }
}
