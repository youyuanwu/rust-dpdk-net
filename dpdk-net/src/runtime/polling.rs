//! Executor-independent scheduling for one network reactor.

use super::{FdNotifier, Reactor, ReactorHandle, Runtime, RxSource};
use crate::api::rte::eth::EthDev;
use crate::api::rte::interrupt::{ArmResult, RxInterrupt};
use crate::device::DpdkDevice;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

// A PMD can discard an entire burst and return zero with packets still queued
// from before arming. Those packets need not generate another interrupt.
const MAX_IDLE_WAIT: Duration = Duration::from_millis(10);

/// RX scheduling policy. Both waiting modes schedule a safety recheck after
/// 10 ms if no earlier wake arrives. This is not a latency guarantee.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PollMode {
    /// Continuously poll and yield to local tasks.
    #[default]
    Busy,
    /// Wait for notifications after the first idle turn.
    Interrupt,
    /// Poll through short idle periods before waiting for RX notifications.
    Adaptive {
        /// Consecutive idle reactor turns before waiting, not packets or elapsed time.
        idle_poll_threshold: NonZeroU32,
    },
}

impl PollMode {
    /// Number of consecutive idle turns before arming RX, or `None` for busy polling.
    pub fn idle_threshold(self) -> Option<NonZeroU32> {
        match self {
            Self::Busy => None,
            Self::Interrupt => Some(NonZeroU32::MIN),
            Self::Adaptive {
                idle_poll_threshold,
            } => Some(idle_poll_threshold),
        }
    }

    /// Prepare one registration per RX queue in queue ID order before worker launch.
    /// Busy polling returns `None` without querying the port or allocating fds.
    ///
    /// # Safety
    /// For waiting modes, uphold [`RxInterrupt::register_port`]'s exclusive
    /// ownership and lifetime requirements until all registrations are released.
    pub unsafe fn register_port(self, dev: &EthDev) -> crate::Result<Option<Vec<RxRegistration>>> {
        let Some(threshold) = self.idle_threshold() else {
            return Ok(None);
        };
        let queues = unsafe { RxInterrupt::register_port(dev)? };
        Ok(Some(
            queues
                .into_iter()
                .map(|rx| RxRegistration::new(rx, threshold))
                .collect(),
        ))
    }
}

/// Transfer this source and idle threshold to the worker owning its RX queue.
/// Executor registration and scheduling state are created on that worker.
pub struct RxRegistration<S = RxInterrupt> {
    source: S,
    threshold: NonZeroU32,
}

impl<S: RxSource> RxRegistration<S> {
    /// Pair a queue notification source with its idle threshold.
    pub fn new(source: S, threshold: NonZeroU32) -> Self {
        Self { source, threshold }
    }
}

/// Drive one reactor with an executor's readiness and timer services.
///
/// Call [`Self::resume`] on every wake before checking cancellation. Poll
/// local tasks, then [`Self::poll_network`]. On `Ready`, yield and reschedule;
/// on `Pending`, register cancellation and park. Close before stopping the port.
pub struct NetworkPoller<R: Runtime, S = RxInterrupt> {
    wait: Option<InterruptWait<R, S>>,
    reactor: Reactor<DpdkDevice>,
    runtime: R,
}

impl<R: Runtime> NetworkPoller<R> {
    /// Busy poll without a queue registration, I/O driver or timer.
    ///
    /// ```no_run
    /// use dpdk_net::device::DpdkDevice;
    /// use dpdk_net::runtime::{NetworkPoller, Reactor, Runtime};
    /// use std::task::Context;
    ///
    /// fn turn(runtime: impl Runtime, reactor: Reactor<DpdkDevice>, cx: &mut Context<'_>)
    ///     -> dpdk_net::Result<()>
    /// {
    ///     let mut poller = NetworkPoller::busy(runtime, reactor);
    ///     assert!(poller.poll_network(cx)?.is_ready());
    ///     poller.close()
    /// }
    /// ```
    pub fn busy(runtime: R, reactor: Reactor<DpdkDevice>) -> Self {
        Self {
            wait: None,
            reactor,
            runtime,
        }
    }
}

impl<R: Runtime, S: RxSource> NetworkPoller<R, S> {
    /// Bind the reactor to its queue's registration on the owning worker.
    /// `None` busy polls. Use [`NetworkPoller::busy`] when there is no source
    /// type to infer. If notifier registration fails, the source is closed.
    pub fn new(
        runtime: R,
        reactor: Reactor<DpdkDevice>,
        registration: Option<RxRegistration<S>>,
    ) -> crate::Result<Self> {
        let wait = registration
            .map(|rx| InterruptWait::new(&runtime, rx))
            .transpose()?;
        Ok(Self {
            wait,
            reactor,
            runtime,
        })
    }

    /// Access sockets and lifecycle state on this poller's reactor.
    pub fn handle(&self) -> ReactorHandle {
        self.reactor.handle()
    }

    /// Check the interrupt control path before running application code.
    pub fn probe(&mut self) -> crate::Result<()> {
        if let Some(wait) = &mut self.wait
            && wait.arm()?
        {
            wait.source
                .finish()
                .map_err(|e| format!("Finish RX interrupt probe: {e}"))?;
            wait.armed = false;
        }
        Ok(())
    }

    /// Finish the previous arm even on cancellation or a successful RX recheck.
    pub fn resume(&mut self, cx: &mut Context<'_>) -> crate::Result<()> {
        if let Some(wait) = &mut self.wait {
            wait.resume(cx)?;
        }
        Ok(())
    }

    /// Drive a bounded turn. Pending means all network wakes are registered.
    pub fn poll_network(&mut self, cx: &mut Context<'_>) -> crate::Result<Poll<()>> {
        if self.wait.as_ref().is_some_and(|wait| wait.armed) {
            return Err("Resume the network poller before polling again".into());
        }
        let progress = self.reactor.poll_turn(self.runtime.now().into());
        let Some(wait) = &mut self.wait else {
            return Ok(Poll::Ready(()));
        };
        if !wait.try_arm(progress || self.reactor.is_shutdown())? {
            return Ok(Poll::Ready(()));
        }

        // An arrival just before arming may not generate an interrupt. Recheck
        // through the normal packet path before registering the remaining wakes.
        let now = self.runtime.now();
        let timestamp = now.into();
        if self.reactor.poll_turn(timestamp) || self.reactor.poll_software_ready(cx).is_ready() {
            return Ok(Poll::Ready(()));
        }
        wait.poll_wait(&self.runtime, cx, now, self.reactor.poll_delay(timestamp))
    }

    /// Deregister the notifier before releasing the queue's interrupt source.
    pub fn close(self) -> crate::Result<()> {
        if let Some(wait) = self.wait {
            wait.close()?;
        }
        Ok(())
    }
}

struct InterruptWait<R: Runtime, S> {
    // Drop the executor registration before the queue, including on unwind.
    notifier: R::Notifier,
    timer: Option<Pin<Box<R::Timer>>>,
    source: S,
    threshold: NonZeroU32,
    idle_turns: u32,
    armed: bool,
}

impl<R: Runtime, S: RxSource> InterruptWait<R, S> {
    fn new(runtime: &R, rx: RxRegistration<S>) -> crate::Result<Self> {
        let notifier = match runtime.register(rx.source.as_fd()) {
            Ok(notifier) => notifier,
            Err(error) => {
                if let Err(cleanup) = rx.source.close() {
                    return Err(format!(
                        "Register RX notifier: {error}; close RX interrupt: {cleanup}"
                    )
                    .into());
                }
                return Err(error.into());
            }
        };
        Ok(Self {
            notifier,
            timer: None,
            source: rx.source,
            threshold: rx.threshold,
            idle_turns: 0,
            armed: false,
        })
    }

    fn arm(&mut self) -> crate::Result<bool> {
        self.armed = self
            .source
            .arm()
            .map_err(|e| format!("Arm RX interrupt: {e}"))?
            == ArmResult::Armed;
        Ok(self.armed)
    }

    fn try_arm(&mut self, active: bool) -> crate::Result<bool> {
        if active {
            self.idle_turns = 0;
            return Ok(false);
        }
        self.idle_turns += 1;
        if self.idle_turns < self.threshold.get() {
            return Ok(false);
        }
        self.idle_turns = 0;
        self.arm()
    }

    fn poll_wait(
        &mut self,
        runtime: &R,
        cx: &mut Context<'_>,
        now: Instant,
        delay: Option<Duration>,
    ) -> crate::Result<Poll<()>> {
        let delay = delay.unwrap_or(MAX_IDLE_WAIT).min(MAX_IDLE_WAIT);
        if delay.is_zero() || self.notifier.poll_readable(cx)?.is_ready() {
            return Ok(Poll::Ready(()));
        }
        let timer = self
            .timer
            .insert(Box::pin(runtime.sleep_until(now + delay)));
        Ok(timer.as_mut().poll(cx))
    }

    fn resume(&mut self, cx: &mut Context<'_>) -> crate::Result<()> {
        if self.armed {
            self.timer = None;
            self.notifier.acknowledge(cx, || {
                self.source
                    .finish()
                    .map_err(|e| format!("Finish RX interrupt: {e}").into())
            })?;
            self.armed = false;
        }
        Ok(())
    }

    fn close(self) -> crate::Result<()> {
        drop(self.notifier);
        drop(self.timer);
        self.source
            .close()
            .map_err(|e| format!("Close RX interrupt: {e}").into())
    }
}

#[cfg(test)]
mod tests;
