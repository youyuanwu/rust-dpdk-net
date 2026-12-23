use super::*;
use crate::api::Result;
use nix::sys::eventfd::EventFd;
use std::cell::{Cell, RefCell};
use std::os::fd::{AsFd, BorrowedFd};
use std::rc::Rc;
use std::task::Waker;

type Events = Rc<RefCell<Vec<&'static str>>>;

struct TestQueue {
    fd: EventFd,
    armed: bool,
    late: bool,
    fail_close: bool,
    events: Events,
}

impl AsFd for TestQueue {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl RxSource for TestQueue {
    fn arm(&mut self) -> Result<ArmResult> {
        assert!(!self.armed);
        if std::mem::take(&mut self.late) {
            return Ok(ArmResult::Retry);
        }
        self.armed = true;
        self.events.borrow_mut().push("arm");
        Ok(ArmResult::Armed)
    }

    fn finish(&mut self) -> Result<()> {
        assert!(std::mem::take(&mut self.armed));
        self.events.borrow_mut().push("finish");
        Ok(())
    }

    fn close(self) -> Result<()> {
        assert!(!self.armed);
        self.events.borrow_mut().push("close");
        if self.fail_close {
            return Err(crate::api::Errno::EIO);
        }
        Ok(())
    }
}

#[derive(Default)]
struct TestRuntime {
    readable: Rc<Cell<bool>>,
    deadline: Cell<Option<Instant>>,
    fail_register: bool,
    events: Events,
}

struct TestNotifier {
    readable: Rc<Cell<bool>>,
    events: Events,
}

impl Drop for TestNotifier {
    fn drop(&mut self) {
        self.events.borrow_mut().push("deregister");
    }
}

impl Runtime for TestRuntime {
    type Notifier = TestNotifier;
    type Timer = std::future::Pending<()>;

    fn register(&self, _: BorrowedFd<'_>) -> std::io::Result<TestNotifier> {
        if self.fail_register {
            return Err(std::io::Error::other("injected registration failure"));
        }
        Ok(TestNotifier {
            readable: self.readable.clone(),
            events: self.events.clone(),
        })
    }

    fn sleep_until(&self, deadline: Instant) -> Self::Timer {
        self.deadline.set(Some(deadline));
        std::future::pending()
    }
}

impl FdNotifier for TestNotifier {
    fn poll_readable(&mut self, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.readable.get() {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }

    fn acknowledge(
        &mut self,
        _: &mut Context<'_>,
        drain: impl FnOnce() -> crate::Result<()>,
    ) -> crate::Result<()> {
        drain()?;
        self.readable.set(false);
        Ok(())
    }
}

impl TestRuntime {
    fn queue(&self) -> Result<TestQueue> {
        Ok(TestQueue {
            fd: EventFd::new()?,
            armed: false,
            late: false,
            fail_close: false,
            events: self.events.clone(),
        })
    }

    fn wait(&self, threshold: NonZeroU32) -> crate::Result<InterruptWait<Self, TestQueue>> {
        InterruptWait::new(self, RxRegistration::new(self.queue()?, threshold))
    }
}

#[test]
fn failed_registration_closes_source_and_preserves_both_errors() -> crate::Result<()> {
    for fail_close in [false, true] {
        let runtime = TestRuntime {
            fail_register: true,
            ..Default::default()
        };
        let mut source = runtime.queue()?;
        source.fail_close = fail_close;
        let rx = RxRegistration::new(source, NonZeroU32::MIN);
        let Err(error) = InterruptWait::new(&runtime, rx) else {
            panic!("Injected registration failure unexpectedly succeeded");
        };
        assert_eq!(*runtime.events.borrow(), ["close"]);
        assert!(error.to_string().contains("injected registration failure"));
        assert_eq!(error.to_string().contains("EIO"), fail_close);
    }
    Ok(())
}

#[test]
fn cancellation_while_parked_finishes_before_deregistering_and_closing() -> crate::Result<()> {
    let runtime = TestRuntime::default();
    let mut wait = runtime.wait(NonZeroU32::MIN)?;
    let mut cx = Context::from_waker(Waker::noop());
    assert!(wait.try_arm(false)?);
    assert!(
        wait.poll_wait(&runtime, &mut cx, runtime.now(), None)?
            .is_pending()
    );
    wait.resume(&mut cx)?;
    assert!(wait.timer.is_none());
    wait.close()?;
    assert_eq!(
        *runtime.events.borrow(),
        ["arm", "finish", "deregister", "close"]
    );
    Ok(())
}

#[test]
fn readable_descriptor_skips_timer_and_rearms() -> crate::Result<()> {
    let runtime = TestRuntime::default();
    let mut wait = runtime.wait(NonZeroU32::MIN)?;
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..2 {
        assert!(wait.try_arm(false)?);
        runtime.readable.set(true);
        assert!(
            wait.poll_wait(&runtime, &mut cx, runtime.now(), None)?
                .is_ready()
        );
        assert!(runtime.deadline.get().is_none());
        wait.resume(&mut cx)?;
    }
    wait.close()?;
    Ok(())
}

#[test]
fn adaptive_counts_consecutive_idle_turns_and_resets_after_retry_and_wake() -> crate::Result<()> {
    let runtime = TestRuntime::default();
    let mut wait = runtime.wait(NonZeroU32::new(2).unwrap())?;
    let mut cx = Context::from_waker(Waker::noop());
    wait.source.late = true;
    assert!(!wait.try_arm(false)?);
    assert!(!wait.try_arm(true)?);
    assert!(!wait.try_arm(false)?);
    assert!(!wait.try_arm(false)?); // Late notification: retry, not an armed wait.
    wait.resume(&mut cx)?;
    for _ in 0..2 {
        assert!(!wait.try_arm(false)?);
        assert!(wait.try_arm(false)?);
        wait.resume(&mut cx)?;
    }
    wait.close()?;
    Ok(())
}

#[test]
fn idle_deadline_respects_earlier_timers_and_bounds_silent_rx() -> crate::Result<()> {
    let runtime = TestRuntime::default();
    let mut wait = runtime.wait(NonZeroU32::MIN)?;
    let mut cx = Context::from_waker(Waker::noop());
    let now = runtime.now();
    let early = Duration::from_millis(2);
    for (delay, expected) in [
        (None, Some(now + MAX_IDLE_WAIT)),
        (Some(Duration::from_secs(60)), Some(now + MAX_IDLE_WAIT)),
        (Some(early), Some(now + early)),
        (Some(Duration::ZERO), None),
    ] {
        assert!(wait.try_arm(false)?);
        let result = wait.poll_wait(&runtime, &mut cx, now, delay)?;
        assert_eq!(result.is_pending(), expected.is_some());
        assert_eq!(runtime.deadline.take(), expected);
        wait.resume(&mut cx)?;
    }
    wait.close()
}
