//! Worker-local RX interrupt control, readiness and deadline tracking.

use super::PollMode;
use dpdk_net::api::rte::eth::EthDev;
use dpdk_net::api::rte::interrupt::{ArmResult, RxInterrupt};
use std::future::Future;
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, RawFd};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::time::{Instant, Sleep, sleep_until};

impl PollMode {
    /// Register queues on the main lcore before distributing them to workers.
    ///
    /// # Safety
    /// The caller must uphold `RxInterrupt::register_port`'s exclusive port
    /// ownership and lifetime requirements until all registrations are dropped.
    pub(in crate::app) unsafe fn register(
        self,
        dev: &EthDev,
    ) -> dpdk_net::Result<Option<Vec<Interrupt>>> {
        let threshold = match self {
            Self::Busy => return Ok(None),
            Self::Interrupt => NonZeroU32::MIN,
            Self::Adaptive {
                idle_poll_threshold,
            } => idle_poll_threshold,
        };
        let queues = unsafe { RxInterrupt::register_port(dev)? };
        Ok(Some(
            queues
                .into_iter()
                .map(|rx| Interrupt {
                    threshold,
                    source: Source::Native(rx),
                })
                .collect(),
        ))
    }
}

/// Queue registration in transit. Bind it to Tokio only after the owning
/// lcore has entered its current-thread runtime.
pub(in crate::app) struct Interrupt {
    threshold: NonZeroU32,
    source: Source,
}

/// Tokio watches the private epoll fd, never the PMD's notification fd.
/// Ring tests substitute a socket because the ring PMD has no RX interrupts.
enum Source {
    Native(RxInterrupt),
    #[cfg(test)]
    Ring(std::os::unix::net::UnixDatagram),
}

impl AsRawFd for Source {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Native(rx) => rx.as_raw_fd(),
            #[cfg(test)]
            Self::Ring(socket) => socket.as_raw_fd(),
        }
    }
}

impl Source {
    fn arm(&mut self) -> dpdk_net::Result<ArmResult> {
        match self {
            Self::Native(rx) => rx
                .arm()
                .map_err(|e| format!("Arm RX interrupt: {e}").into()),
            #[cfg(test)]
            Self::Ring(_) => Ok(ArmResult::Armed),
        }
    }

    fn finish(&mut self) -> dpdk_net::Result<()> {
        match self {
            Self::Native(rx) => rx
                .finish()
                .map_err(|e| format!("Finish RX interrupt: {e}").into()),
            #[cfg(test)]
            Self::Ring(socket) => loop {
                match socket.recv(&mut [0]) {
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            },
        }
    }

    fn close(self) -> dpdk_net::Result<()> {
        match self {
            Self::Native(rx) => rx
                .close()
                .map_err(|e| format!("Close RX interrupt: {e}").into()),
            #[cfg(test)]
            Self::Ring(_) => Ok(()),
        }
    }
}

/// Worker-local state spanning reactor turns. `waiting` means a successful
/// arm still needs a matching finish, even if the worker never went to sleep.
pub(super) struct IdleWait {
    rx: AsyncFd<Source>,
    threshold: NonZeroU32,
    idle_turns: u32,
    waiting: bool,
    timer: Option<Pin<Box<Sleep>>>,
}

impl IdleWait {
    pub(super) fn new(interrupt: Interrupt) -> dpdk_net::Result<Self> {
        // The source owns the same epoll fd (or test socket) until into_inner.
        let rx = unsafe { AsyncFd::register_with_interest(interrupt.source, Interest::READABLE) }?;
        Ok(Self {
            rx,
            threshold: interrupt.threshold,
            idle_turns: 0,
            waiting: false,
            timer: None,
        })
    }

    /// Exercise the control path at startup without waiting for a packet.
    pub(super) fn probe(&mut self) -> dpdk_net::Result<()> {
        if self.rx.get_mut().arm()? == ArmResult::Armed {
            self.rx.get_mut().finish()?;
        }
        Ok(())
    }

    pub(super) fn try_arm(&mut self, active: bool) -> dpdk_net::Result<bool> {
        if active {
            self.idle_turns = 0;
            return Ok(false);
        }
        self.idle_turns += 1;
        if self.idle_turns < self.threshold.get() {
            return Ok(false);
        }
        self.idle_turns = 0;
        self.waiting = self.rx.get_mut().arm()? == ArmResult::Armed;
        Ok(self.waiting)
    }

    /// Keep the timer alive across `Pending`. Its deadline is relative to the
    /// reactor's timestamp, not the later instant when Tokio registers it.
    pub(super) fn poll_wait(
        &mut self,
        cx: &mut Context<'_>,
        now: Instant,
        delay: Option<Duration>,
    ) -> Poll<std::io::Result<()>> {
        if self.rx.poll_read_ready(cx)?.is_ready() {
            return Poll::Ready(Ok(()));
        }
        let Some(delay) = delay else {
            return Poll::Pending;
        };
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(sleep_until(now + delay)));
        if delay.is_zero() || timer.as_mut().poll(cx).is_ready() {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }

    pub(super) fn resume(&mut self, cx: &mut Context<'_>) -> dpdk_net::Result<()> {
        if !self.waiting {
            return Ok(());
        }
        // A local task, timer or post-arm recheck can win before RX readiness.
        match self.rx.poll_read_ready_mut(cx)? {
            Poll::Ready(mut ready) => {
                // Drain the source before clearing Tokio's cached readiness.
                ready.get_inner_mut().finish()?;
                ready.clear_ready();
            }
            Poll::Pending => self.rx.get_mut().finish()?,
        }
        self.waiting = false;
        self.timer = None;
        Ok(())
    }

    pub(super) fn close(self) -> dpdk_net::Result<()> {
        self.rx.into_inner().close()
    }
}

impl Interrupt {
    #[cfg(test)]
    pub(in crate::app) fn ring(
        threshold: NonZeroU32,
    ) -> std::io::Result<(Self, std::os::unix::net::UnixDatagram)> {
        let (socket, sender) = std::os::unix::net::UnixDatagram::pair()?;
        socket.set_nonblocking(true)?;
        Ok((
            Self {
                threshold,
                source: Source::Ring(socket),
            },
            sender,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;
    use std::task::Waker;

    #[tokio::test]
    async fn idle_wait_counts_consecutive_turns_and_resets_after_wake() -> dpdk_net::Result<()> {
        let (interrupt, signal) = Interrupt::ring(NonZeroU32::new(2).unwrap())?;
        let mut idle = IdleWait::new(interrupt)?;
        idle.probe()?;
        assert!(!idle.try_arm(false)?);
        assert!(!idle.try_arm(true)?);
        assert!(!idle.try_arm(false)?);
        assert!(idle.try_arm(false)?);

        let mut cx = Context::from_waker(Waker::noop());
        let now = Instant::now();
        assert!(idle.poll_wait(&mut cx, now, None)?.is_pending());
        signal.send(&[1])?;
        tokio::time::timeout(
            Duration::from_secs(1),
            poll_fn(|cx| idle.poll_wait(cx, now, None)),
        )
        .await??;
        idle.resume(&mut cx)?;

        assert!(!idle.try_arm(false)?);
        assert!(idle.try_arm(false)?);
        assert!(idle.poll_wait(&mut cx, Instant::now(), None)?.is_pending());
        assert!(
            idle.poll_wait(&mut cx, Instant::now(), Some(Duration::ZERO))?
                .is_ready()
        );
        idle.resume(&mut cx)?;
        idle.close()
    }
}
