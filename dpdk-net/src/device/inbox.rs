//! Bounded SPSC delivery with an optional sleeping consumer.
//!
//! The ring owns the messages; the waker only tells the consumer to poll.
//! Multiple pushes can share a wake, and busy polling needs no registration.

use atomic_waker::AtomicWaker;
use std::sync::Arc;
use std::task::{Context, Poll};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TrySendError<T> {
    Full(T),
    Disconnected(T),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TryRecvError {
    Empty,
    Disconnected,
}

pub(super) struct Sender<T> {
    ring: Option<rtrb::Producer<T>>,
    ready: Arc<AtomicWaker>,
}

pub(super) struct Receiver<T> {
    ring: rtrb::Consumer<T>,
    ready: Arc<AtomicWaker>,
    disconnected: bool,
}

pub(super) fn channel<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let (tx, rx) = rtrb::RingBuffer::new(capacity);
    let ready = Arc::new(AtomicWaker::new());
    (
        Sender {
            ring: Some(tx),
            ready: ready.clone(),
        },
        Receiver {
            ring: rx,
            ready,
            disconnected: false,
        },
    )
}

impl<T> Sender<T> {
    pub(super) fn try_send(&mut self, value: T) -> Result<(), TrySendError<T>> {
        let Some(ring) = self.ring.as_mut().filter(|ring| !ring.is_abandoned()) else {
            return Err(TrySendError::Disconnected(value));
        };
        ring.push(value)
            .map_err(|rtrb::PushError::Full(value)| TrySendError::Full(value))?;
        self.ready.wake();
        Ok(())
    }

    /// Release queued values when the receiver is gone. Report the transition once.
    pub(super) fn reap_disconnected(&mut self) -> bool {
        self.ring.take_if(|ring| ring.is_abandoned()).is_some()
    }

    pub(super) fn is_disconnected(&self) -> bool {
        self.ring.as_ref().is_none_or(rtrb::Producer::is_abandoned)
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        // Publish abandonment before waking a receiver that may park again.
        drop(self.ring.take());
        self.ready.wake();
    }
}

impl<T> Receiver<T> {
    /// Drain published messages, report disconnection once, then stay empty.
    pub(super) fn try_recv(&mut self) -> Result<T, TryRecvError> {
        if let Ok(value) = self.ring.pop() {
            return Ok(value);
        }
        if self.disconnected || !self.ring.is_abandoned() {
            return Err(TryRecvError::Empty);
        }
        // The last enqueue may have raced the first pop before sender drop.
        self.ring.pop().map_err(|_| {
            self.disconnected = true;
            TryRecvError::Disconnected
        })
    }

    pub(super) fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<()> {
        // An enqueue before registration is visible in the ring; one after it
        // wakes this consumer. Only the normal receive path removes messages.
        self.ready.register(cx.waker());
        if !self.ring.is_empty() || (!self.disconnected && self.ring.is_abandoned()) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Waker;

    #[test]
    fn queued_values_drain_before_a_single_disconnect_notification() {
        let (mut tx, mut rx) = channel(1);
        tx.try_send(1).unwrap();
        assert_eq!(tx.try_send(2), Err(TrySendError::Full(2)));
        drop(tx);

        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(rx.try_recv(), Ok(1));
        assert!(rx.poll_ready(&mut cx).is_ready());
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
        assert!(rx.poll_ready(&mut cx).is_pending());
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn disconnected_receiver_takes_precedence_over_full_and_returns_value() {
        let (mut tx, rx) = channel(1);
        tx.try_send(1).unwrap();
        drop(rx);
        assert_eq!(tx.try_send(2), Err(TrySendError::Disconnected(2)));
        assert!(tx.reap_disconnected());
        assert!(!tx.reap_disconnected());
        assert_eq!(tx.try_send(3), Err(TrySendError::Disconnected(3)));
    }
}
