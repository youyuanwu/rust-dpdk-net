//! Bounded distribution of received ARP replies from queue zero.

use rtrb::{Consumer, Producer, RingBuffer};
use smoltcp::wire::{ArpOperation, ArpPacket, ArpRepr, EthernetFrame, EthernetProtocol};

/// Maximum pending replies per receiving worker.
pub const ARP_INBOX_CAPACITY: usize = 64;
pub(crate) const ARP_FRAME_SIZE: usize = 42;

/// Queue-local transport counters, not counts of accepted neighbor updates.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArpStats {
    pub forwarded: u64,
    pub received: u64,
    pub overflow: u64,
    pub disconnected: u64,
    pub unexpected_queue: u64,
}

enum Endpoint {
    Sender(Vec<(u16, Producer<[u8; ARP_FRAME_SIZE]>)>),
    Receiver(Consumer<[u8; ARP_FRAME_SIZE]>),
}

/// One queue's endpoint in a queue-zero ARP-reply fan-out.
///
/// Each device must use the same local MAC/IP identity. Wire ARP must reach
/// queue zero; unexpected placement is reported but still processed locally.
/// Full or disconnected destinations lose only their new copy, with reporting.
pub struct ArpFanout {
    queue_id: u16,
    endpoint: Endpoint,
    stats: ArpStats,
    producer_disconnected: bool,
}

impl ArpFanout {
    /// Create endpoints in the supplied order, including queue zero exactly once.
    pub fn new(queue_ids: &[u16]) -> crate::Result<Vec<Self>> {
        if queue_ids.len() < 2 || !queue_ids.contains(&0) {
            return Err("ARP fan-out needs at least two queues, including queue zero".into());
        }
        for (index, queue) in queue_ids.iter().enumerate() {
            if queue_ids[..index].contains(queue) {
                return Err(format!("Duplicate ARP queue ID: {queue}").into());
            }
        }

        let mut senders = Vec::with_capacity(queue_ids.len() - 1);
        let mut endpoints = Vec::with_capacity(queue_ids.len());
        for &queue_id in queue_ids {
            let endpoint = if queue_id == 0 {
                Endpoint::Sender(Vec::new())
            } else {
                let (sender, receiver) = RingBuffer::new(ARP_INBOX_CAPACITY);
                senders.push((queue_id, sender));
                Endpoint::Receiver(receiver)
            };
            endpoints.push(Self {
                queue_id,
                endpoint,
                stats: ArpStats::default(),
                producer_disconnected: false,
            });
        }
        endpoints
            .iter_mut()
            .find(|endpoint| endpoint.queue_id == 0)
            .expect("Queue zero was validated")
            .endpoint = Endpoint::Sender(senders);
        Ok(endpoints)
    }

    pub fn queue_id(&self) -> u16 {
        self.queue_id
    }

    pub fn stats(&self) -> ArpStats {
        self.stats
    }

    pub(crate) fn forward(&mut self, bytes: &[u8]) {
        let Ok(frame) = EthernetFrame::new_checked(bytes) else {
            return;
        };
        if frame.ethertype() != EthernetProtocol::Arp {
            return;
        }
        let Endpoint::Sender(senders) = &mut self.endpoint else {
            self.stats.unexpected_queue += 1;
            if self.stats.unexpected_queue.is_power_of_two() {
                tracing::warn!(
                    queue_id = self.queue_id,
                    count = self.stats.unexpected_queue,
                    "Wire ARP arrived outside queue zero; processing locally without fan-out"
                );
            }
            return;
        };
        let Ok(packet) = ArpPacket::new_checked(frame.payload()) else {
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
            if sender.is_abandoned() {
                self.stats.disconnected += 1;
                if self.stats.disconnected.is_power_of_two() {
                    tracing::warn!(
                        queue_id,
                        dropped = self.stats.disconnected,
                        "ARP recipient disconnected; dropping its reply copy"
                    );
                }
            } else if sender.push(reply).is_err() {
                self.stats.overflow += 1;
                if self.stats.overflow.is_power_of_two() {
                    tracing::warn!(
                        queue_id,
                        dropped = self.stats.overflow,
                        "ARP inbox full; dropping newest copy and leaving discovery to retry"
                    );
                }
            } else {
                self.stats.forwarded += 1;
            }
        }
    }

    pub(crate) fn receive(&mut self) -> Option<[u8; ARP_FRAME_SIZE]> {
        let Endpoint::Receiver(receiver) = &mut self.endpoint else {
            return None;
        };
        match receiver.pop() {
            Ok(reply) => {
                self.stats.received += 1;
                Some(reply)
            }
            Err(_) => {
                if receiver.is_abandoned() && !self.producer_disconnected {
                    self.producer_disconnected = true;
                    self.stats.disconnected += 1;
                    tracing::warn!(
                        queue_id = self.queue_id,
                        "ARP queue zero disconnected; new neighbor resolution needs its return"
                    );
                }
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
