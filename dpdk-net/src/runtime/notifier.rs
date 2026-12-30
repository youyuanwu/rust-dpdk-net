//! Worker-local executor services for interrupt-assisted polling.

use std::io;
use std::os::fd::BorrowedFd;
use std::task::{Context, Poll};
use std::time::Instant;

/// Readiness and timers for one worker. Registration must not spawn a task
/// or take ownership of the queue's original descriptor.
pub trait Runtime {
    /// Worker-local source of descriptor readiness notifications.
    type Notifier: FdNotifier;
    /// Cancellable future that becomes ready at a monotonic deadline.
    type Timer: Future<Output = ()>;

    /// The monotonic clock used by `sleep_until`. Executors with a virtual
    /// clock must override this so network and timer deadlines advance together.
    fn now(&self) -> Instant {
        Instant::now()
    }

    /// Watch the descriptor for readability. The notifier must own any
    /// duplicate it needs and deregister it on drop.
    fn register(&self, fd: BorrowedFd<'_>) -> io::Result<Self::Notifier>;

    /// Wake at an absolute monotonic deadline. Dropping the timer cancels it.
    fn sleep_until(&self, deadline: Instant) -> Self::Timer;
}

/// Readiness for a single queue. Only the interrupt source consumes events.
pub trait FdNotifier {
    /// Observe readiness without clearing it. Register `cx` before returning pending.
    fn poll_readable(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;

    /// Observe the current edge, then call `drain` exactly once even if the
    /// descriptor is not readable. A timer, cancellation or post-arm recheck
    /// may have won. Only clear the observed edge, and only after a successful drain.
    fn acknowledge(
        &mut self,
        cx: &mut Context<'_>,
        drain: impl FnOnce() -> crate::Result<()>,
    ) -> crate::Result<()>;
}
