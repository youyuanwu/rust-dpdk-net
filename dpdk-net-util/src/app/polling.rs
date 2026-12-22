//! The idle policy is independent of worker lifetime and application scheduling.

use super::interrupt::{IdleWait, Interrupt};
use dpdk_net::device::DpdkDevice;
use dpdk_net::runtime::Reactor;
use std::num::NonZeroU32;
use std::task::Context;
use tokio::time::Instant;

/// RX scheduling policy for all queues on an application port.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PollMode {
    /// Continuously poll and yield to local tasks.
    #[default]
    Busy,
    /// Wait for notifications after the first idle turn.
    Interrupt,
    /// Keep polling across short gaps before waiting for notifications.
    Adaptive { idle_poll_threshold: NonZeroU32 },
}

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

    pub(super) fn poll_idle(
        &mut self,
        cx: &mut Context<'_>,
        reactor: &mut Reactor<DpdkDevice>,
        active: bool,
    ) -> dpdk_net::Result<()> {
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
                return Ok(());
            }
        }
        cx.waker().wake_by_ref();
        Ok(())
    }

    pub(super) fn close(self) -> dpdk_net::Result<()> {
        match self {
            Self::Busy => Ok(()),
            Self::Interrupt(idle) => idle.close(),
        }
    }
}
