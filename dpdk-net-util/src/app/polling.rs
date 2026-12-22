use super::WorkerSetup;
use dpdk_net::api::rte::eth::EthDev;
use dpdk_net::api::rte::interrupt::{ArmResult, RxInterrupt};
use dpdk_net::device::DpdkDevice;
use dpdk_net::runtime::Reactor;
use std::future::{Future, poll_fn};
use std::num::NonZeroU32;
use std::os::fd::{AsRawFd, RawFd};
use std::pin::{Pin, pin};
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;
use tokio::time::{Instant, Sleep, sleep_until};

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

impl PollMode {
    pub(super) unsafe fn register(self, dev: &EthDev) -> dpdk_net::Result<Option<Vec<Interrupt>>> {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting(usize),
    Running,
    Draining,
    Failed,
}

/// A retained phase lets late subscribers observe failure or completion too.
pub(super) struct WorkerLifecycle(watch::Sender<Phase>);

impl WorkerLifecycle {
    pub(super) fn new(queues: usize) -> Self {
        Self(watch::Sender::new(Phase::Starting(queues)))
    }

    async fn wait_for(&self, predicate: impl Fn(&Phase) -> bool) -> Phase {
        *self
            .0
            .subscribe()
            .wait_for(predicate)
            .await
            .expect("Lifecycle sender is alive")
    }

    async fn ready(&self) -> dpdk_net::Result<()> {
        self.0.send_if_modified(|phase| {
            let Phase::Starting(remaining) = phase else {
                return false;
            };
            *remaining -= 1;
            if *remaining != 0 {
                return false;
            }
            *phase = Phase::Running;
            true
        });
        if self
            .wait_for(|phase| !matches!(phase, Phase::Starting(_)))
            .await
            == Phase::Failed
        {
            return Err("Cancelled during interrupt startup".into());
        }
        Ok(())
    }

    pub(super) async fn callback_done(&self, last: bool) {
        if last {
            self.0.send_if_modified(|phase| {
                if *phase == Phase::Failed {
                    return false;
                }
                *phase = Phase::Draining;
                true
            });
        } else {
            self.wait_for(|phase| matches!(phase, Phase::Draining | Phase::Failed))
                .await;
        }
    }

    pub(super) fn fail(&self) {
        self.0.send_replace(Phase::Failed);
    }
}

pub(super) struct Interrupt {
    threshold: NonZeroU32,
    source: Source,
}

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

struct IdleWait {
    rx: AsyncFd<Source>,
    threshold: NonZeroU32,
    idle_turns: u32,
    waiting: bool,
    timer: Option<Pin<Box<Sleep>>>,
}

impl IdleWait {
    fn new(interrupt: Interrupt) -> dpdk_net::Result<Self> {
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

    fn probe(&mut self) -> dpdk_net::Result<()> {
        if self.rx.get_mut().arm()? == ArmResult::Armed {
            self.rx.get_mut().finish()?;
        }
        Ok(())
    }

    fn try_arm(&mut self, active: bool) -> dpdk_net::Result<bool> {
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

    fn poll_wait(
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

    fn resume(&mut self, cx: &mut Context<'_>) -> dpdk_net::Result<()> {
        if !self.waiting {
            return Ok(());
        }
        // A local task, timer or post-arm recheck can win before RX readiness.
        match self.rx.poll_read_ready_mut(cx)? {
            Poll::Ready(mut ready) => {
                ready.get_inner_mut().finish()?;
                ready.clear_ready();
            }
            Poll::Pending => self.rx.get_mut().finish()?,
        }
        self.waiting = false;
        self.timer = None;
        Ok(())
    }

    fn close(self) -> dpdk_net::Result<()> {
        self.rx.into_inner().close()
    }
}

impl Interrupt {
    #[cfg(test)]
    pub(super) fn ring(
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

    pub(super) async fn run(
        self,
        setup: &WorkerSetup,
        mut reactor: Reactor<DpdkDevice>,
        work: impl Future<Output = ()>,
    ) -> dpdk_net::Result<()> {
        let mut idle = IdleWait::new(self)?;
        let result = async {
            idle.probe()?;
            let lifecycle = setup
                .lifecycle
                .as_ref()
                .expect("Missing interrupt worker group");
            lifecycle.ready().await?;
            let mut failure = pin!(lifecycle.wait_for(|phase| *phase == Phase::Failed));
            let handle = reactor.handle();
            let mut work = pin!(work);
            poll_fn(|cx| {
                idle.resume(cx)?;
                if setup.failed.load(Ordering::Acquire) {
                    return Poll::Ready(Err("Cancelled after worker failure".into()));
                }
                if (handle.tcp_group_closed() || handle.udp_group_closed()) && !setup.drained() {
                    return Poll::Ready(Err("Socket group closed unexpectedly".into()));
                }

                // Drive the LocalSet first on every wake. Even a task that writes
                // and immediately goes pending gets an egress turn before we park.
                if work.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Ok(()));
                }
                let progress = reactor.poll_turn(Instant::now().into_std().into());
                if idle.try_arm(progress || handle.is_shutdown())? {
                    // Recheck the queue after arming to cover packets that arrived
                    // just before interrupts were enabled.
                    let now = Instant::now();
                    let timestamp = now.into_std().into();
                    if !reactor.poll_turn(timestamp)
                        && reactor.poll_software_ready(cx).is_pending()
                        && failure.as_mut().poll(cx).is_pending()
                        && idle
                            .poll_wait(cx, now, reactor.poll_delay(timestamp))?
                            .is_pending()
                    {
                        return Poll::Pending;
                    }
                }
                cx.waker().wake_by_ref();
                Poll::Pending
            })
            .await
        }
        .await;
        let close = idle.close();
        if let (Err(cause), Err(cleanup)) = (&result, &close) {
            return Err(format!("{cause}; {cleanup}").into());
        }
        result.and(close)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::task::{Wake, Waker};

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

    #[test]
    fn failed_launch_releases_waiters_and_rejects_late_arrivals() {
        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Release);
            }
        }

        let lifecycle = WorkerLifecycle::new(3);
        let signaled = Arc::new(Flag(AtomicBool::new(false)));
        let waker = Waker::from(signaled.clone());
        let mut cx = Context::from_waker(&waker);
        let mut first = pin!(lifecycle.ready());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        lifecycle.fail();
        assert!(signaled.0.load(Ordering::Acquire));
        assert!(matches!(first.poll(&mut cx), Poll::Ready(Err(_))));
        let late = pin!(lifecycle.ready());
        assert!(matches!(late.poll(&mut cx), Poll::Ready(Err(_))));
    }
}
