//! Decide whether a worker should poll again or wait for network readiness.

use super::rx_interrupt::{IdleWait, Interrupt};
use dpdk_net::device::DpdkDevice;
use dpdk_net::runtime::Reactor;
use std::num::NonZeroU32;
use std::task::{Context, Poll};
use tokio::time::Instant;

/// RX scheduling policy for all queues on an application port.
/// Both waiting modes schedule a safety recheck after 10 ms if no earlier
/// wake arrives. This is a timer deadline, not a latency guarantee.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PollMode {
    /// Continuously poll and yield to local tasks.
    #[default]
    Busy,
    /// Wait for notifications after the first idle turn.
    Interrupt,
    /// Wait after `idle_poll_threshold` consecutive idle reactor turns, not
    /// packets or elapsed microseconds. Progress resets the count.
    Adaptive { idle_poll_threshold: NonZeroU32 },
}

/// Both waiting modes use the same interrupt path. `Interrupt` is equivalent
/// to an adaptive threshold of one; `Busy` needs no I/O or timer driver.
pub(super) enum PollDriver {
    Busy,
    Interrupt(IdleWait),
}

impl PollDriver {
    pub(super) fn new(interrupt: Option<Interrupt>) -> dpdk_net::Result<Self> {
        match interrupt {
            Some(rx) => Ok(Self::Interrupt(IdleWait::new(rx)?)),
            None => Ok(Self::Busy),
        }
    }

    pub(super) fn probe(&mut self) -> dpdk_net::Result<()> {
        if let Self::Interrupt(idle) = self {
            idle.probe()?;
        }
        Ok(())
    }

    pub(super) fn resume(&mut self, cx: &mut Context<'_>) -> dpdk_net::Result<()> {
        if let Self::Interrupt(idle) = self {
            idle.resume(cx)?;
        }
        Ok(())
    }

    /// Return `Pending` only after registering the network and timer wakes.
    /// The worker must also check cancellation before parking.
    pub(super) fn poll_idle(
        &mut self,
        cx: &mut Context<'_>,
        reactor: &mut Reactor<DpdkDevice>,
        active: bool,
    ) -> dpdk_net::Result<Poll<()>> {
        if let Self::Interrupt(idle) = self
            && idle.try_arm(active)?
        {
            // Recheck after arming to cover arrivals just before enable.
            let now = Instant::now();
            let timestamp = now.into_std().into();
            if !reactor.poll_turn(timestamp)
                && reactor.poll_software_ready(cx).is_pending()
                && idle
                    .poll_wait(cx, now, reactor.poll_delay(timestamp))?
                    .is_pending()
            {
                return Ok(Poll::Pending);
            }
        }
        Ok(Poll::Ready(()))
    }

    pub(super) fn close(self) -> dpdk_net::Result<()> {
        match self {
            Self::Busy => Ok(()),
            Self::Interrupt(idle) => idle.close(),
        }
    }
}
