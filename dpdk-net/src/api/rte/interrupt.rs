//! Per-queue RX interrupt registration. The PMD owns the notification fd;
//! the worker owns a private epoll instance that can be watched for readability.

use std::collections::HashSet;
use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard};

use dpdk_net_sys::ffi;
use nix::sys::epoll::{Epoll, EpollCreateFlags};
use tracing::error;

use super::eth::{EthDev, PortId, QueueId};
use crate::api::error::check_negative_errno;
use crate::api::{Errno, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    /// Disable masks the queue; DPDK's epoll callback consumes the eventfd.
    Mask,
    /// Disable retrieves a completion event that the epoll callback leaves unread.
    Completion,
}

impl Policy {
    fn for_driver(driver: &CStr) -> Option<Self> {
        match driver.to_bytes() {
            b"net_virtio" => Some(Self::Mask),
            #[cfg(feature = "test-utils")]
            b"net_mock" => Some(Self::Mask),
            b"mlx5_pci" | b"mlx5_auxiliary" | b"net_mlx5" | b"net_mana" => Some(Self::Completion),
            _ => None,
        }
    }
}

/// Result of preparing a queue for an interrupt-assisted wait.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub enum ArmResult {
    /// Recheck RX and software work before sleeping. Call `finish` on every exit.
    Armed,
    /// A late notification was consumed. Poll again instead of sleeping.
    Retry,
}

/// A queue notification source. Its descriptor is for readiness only;
/// `finish` consumes notifications even when another wake source wins.
pub trait RxSource: AsFd {
    /// Arm the queue, or request a retry if a late event was consumed.
    fn arm(&mut self) -> Result<ArmResult>;
    /// Acknowledge one successful arm.
    fn finish(&mut self) -> Result<()>;
    /// Release the registration, including any outstanding arm.
    fn close(self) -> Result<()>;
}

/// Software registration state, not a hardware mask. A one-shot completion
/// may still arrive in `Polling` after a timer or software wake.
#[derive(PartialEq, Eq)]
enum State {
    Registered,
    Waiting,
    Polling,
    Closed,
}

trait InterruptOps {
    fn fd(&self, queue: QueueId) -> RawFd;
    fn control(&self, queue: QueueId, epfd: RawFd, op: u32) -> Result<()>;
    fn enable(&mut self, queue: QueueId) -> Result<()>;
    fn disable(&mut self, queue: QueueId) -> Result<()>;
    fn dispatch(&self, epfd: RawFd) -> Result<bool>;
}

#[derive(Clone)]
struct NativePort {
    id: PortId,
    // RSS separates packet queues, but interrupt enable/disable can touch
    // port-wide driver state. Each worker has its own `&mut self`, so only
    // a multi-queue port needs a shared lock. Keep it off the packet path.
    control_lock: Option<Arc<Mutex<()>>>,
}

impl NativePort {
    fn new(id: PortId, queues: u16) -> Self {
        Self {
            id,
            control_lock: (queues > 1).then(|| Arc::new(Mutex::new(()))),
        }
    }

    fn lock_control(&self) -> Option<MutexGuard<'_, ()>> {
        self.control_lock
            .as_ref()
            .map(|lock| lock.lock().expect("RX interrupt lock poisoned"))
    }
}

impl InterruptOps for NativePort {
    fn fd(&self, queue: QueueId) -> RawFd {
        unsafe { ffi::rte_eth_dev_rx_intr_ctl_q_get_fd(self.id, queue) }
    }

    fn control(&self, queue: QueueId, epfd: RawFd, op: u32) -> Result<()> {
        check_negative_errno(unsafe {
            ffi::rte_eth_dev_rx_intr_ctl_q(self.id, queue, epfd, op as i32, std::ptr::null_mut())
        })
    }

    fn enable(&mut self, queue: QueueId) -> Result<()> {
        let _lock = self.lock_control();
        check_negative_errno(unsafe { ffi::rte_eth_dev_rx_intr_enable(self.id, queue) })
    }

    fn disable(&mut self, queue: QueueId) -> Result<()> {
        let _lock = self.lock_control();
        check_negative_errno(unsafe { ffi::rte_eth_dev_rx_intr_disable(self.id, queue) })
    }

    fn dispatch(&self, epfd: RawFd) -> Result<bool> {
        let mut event = MaybeUninit::uninit();
        let count = unsafe { ffi::rte_epoll_wait(epfd, event.as_mut_ptr(), 1, 0) };
        Errno::result(count).map(|n| n != 0)
    }
}

/// An exclusive RX queue registration. Transfer it to the queue's worker
/// before arming and close it before stopping the device. Multi-queue ports
/// share one interrupt control lock across workers, regardless of driver.
pub struct RxInterrupt(Registration<NativePort>);

struct Registration<O: InterruptOps> {
    port: PortId,
    queue: QueueId,
    policy: Policy,
    ops: O,
    epoll: Epoll,
    state: State,
}

impl AsFd for RxInterrupt {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.epoll.0.as_fd()
    }
}

impl AsRawFd for RxInterrupt {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl<O: InterruptOps> AsRawFd for Registration<O> {
    fn as_raw_fd(&self) -> RawFd {
        self.epoll.0.as_raw_fd()
    }
}

impl RxInterrupt {
    /// Register every RX queue in queue ID order, before launching workers.
    ///
    /// # Safety
    /// The caller must exclusively own a started port configured with
    /// `EthDevBuilder::rx_interrupts`, with no other RX interrupt registrations.
    /// Keep the port and EAL alive and unchanged until all guards are dropped.
    /// Only the queue owner may operate its guard once polling starts. Use
    /// the exposed epoll fd only to observe readiness, never to add events.
    pub unsafe fn register_port(dev: &EthDev) -> crate::Result<Vec<Self>> {
        let port = dev.port_id();
        let info = dev.info()?;
        if info.driver_name.is_null() {
            return Err(format!("Port {port}: missing RX interrupt driver name").into());
        }
        let driver = unsafe { CStr::from_ptr(info.driver_name) };
        let policy = Policy::for_driver(driver)
            .ok_or_else(|| format!("Port {port}: unsupported RX interrupt PMD {driver:?}"))?;
        let ops = NativePort::new(port, info.nb_rx_queues);
        let queues = Registration::register(port, info.nb_rx_queues, policy, ops)?;
        Ok(queues.into_iter().map(Self).collect())
    }

    /// Service late events before arming. Never sleep without a post-arm RX recheck.
    pub fn arm(&mut self) -> Result<ArmResult> {
        self.0.arm()
    }

    /// End an armed wait on any wake, cancellation or successful RX recheck.
    /// Completion-channel hardware may still deliver a late event.
    pub fn finish(&mut self) -> Result<()> {
        self.0.finish()
    }

    /// Finish any pending wait and unregister, reporting teardown errors.
    pub fn close(mut self) -> Result<()> {
        self.0.unregister()
    }
}

impl RxSource for RxInterrupt {
    fn arm(&mut self) -> Result<ArmResult> {
        RxInterrupt::arm(self)
    }

    fn finish(&mut self) -> Result<()> {
        RxInterrupt::finish(self)
    }

    fn close(self) -> Result<()> {
        RxInterrupt::close(self)
    }
}

impl<O: InterruptOps> Registration<O> {
    fn register(port: PortId, queues: u16, policy: Policy, ops: O) -> crate::Result<Vec<Self>>
    where
        O: Clone,
    {
        if queues == 0 {
            return Err(format!("Port {port}: no RX queues configured").into());
        }
        // ethdev translates -EEXIST to success. Check all fds before the first ADD.
        let mut seen = HashSet::new();
        for queue in 0..queues {
            let fd = ops.fd(queue);
            if fd < 0 {
                return Err(format!("Port {port} queue {queue}: no RX interrupt fd").into());
            }
            if !seen.insert(fd) {
                return Err(
                    format!("Port {port} queue {queue}: shared RX interrupt fd {fd}").into(),
                );
            }
        }

        let mut registrations = Vec::with_capacity(queues.into());
        for queue in 0..queues {
            let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)
                .map_err(|e| format!("Port {port} queue {queue}: create RX epoll: {e}"))?;
            ops.control(queue, epoll.0.as_raw_fd(), ffi::RTE_INTR_EVENT_ADD)
                .map_err(|e| format!("Port {port} queue {queue}: register RX interrupt: {e}"))?;
            registrations.push(Self {
                port,
                queue,
                policy,
                ops: ops.clone(),
                epoll,
                state: State::Registered,
            });
        }
        Ok(registrations)
    }

    /// Report stale notifications even when there is no new epoll edge.
    /// The caller must recheck RX rather than assume one event per packet.
    fn drain(&mut self) -> Result<bool> {
        let mut pending = false;
        loop {
            let event = self.ops.dispatch(self.as_raw_fd())?;
            pending |= event;
            if self.policy == Policy::Completion {
                // EAL does not read external completion channels. Disable consumes
                // one event, or returns EAGAIN without cancelling a one-shot arm.
                match self.ops.disable(self.queue) {
                    Ok(()) => {
                        pending = true;
                        continue;
                    }
                    Err(Errno::EAGAIN) => {}
                    Err(error) => return Err(error),
                }
            }
            if !event {
                return Ok(pending);
            }
        }
    }

    fn arm(&mut self) -> Result<ArmResult> {
        if self.state == State::Waiting {
            return Err(Errno::EALREADY);
        }
        if self.state == State::Polling && self.drain()? {
            return Ok(ArmResult::Retry);
        }
        self.ops.enable(self.queue)?;
        self.state = State::Waiting;
        Ok(ArmResult::Armed)
    }

    fn finish(&mut self) -> Result<()> {
        if self.state != State::Waiting {
            return Err(Errno::EINVAL);
        }
        if self.policy == Policy::Mask {
            self.ops.disable(self.queue)?;
        }
        self.state = State::Polling;
        self.drain()?;
        Ok(())
    }

    fn unregister(&mut self) -> Result<()> {
        let finish = match self.state {
            State::Waiting => self.finish(),
            State::Polling if self.policy == Policy::Completion => self.drain().map(|_| ()),
            _ => Ok(()),
        };
        // Attempt DEL even after a finish error, while the private epoll fd is valid.
        let remove = self
            .ops
            .control(self.queue, self.as_raw_fd(), ffi::RTE_INTR_EVENT_DEL);
        self.state = State::Closed;
        if let (Err(_), Err(error)) = (finish, remove) {
            error!(port = self.port, queue = self.queue, %error, "Failed to remove RX interrupt after cleanup failure");
        }
        finish.and(remove)
    }
}

impl<O: InterruptOps> Drop for Registration<O> {
    fn drop(&mut self) {
        if self.state != State::Closed
            && let Err(error) = self.unregister()
        {
            error!(port = self.port, queue = self.queue, %error, "Failed to clean up RX interrupt");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct FakePort {
        fds: Vec<RawFd>,
        fail_add: Option<QueueId>,
        registrations: RefCell<Vec<(QueueId, u32)>>,
        enables: RefCell<Vec<QueueId>>,
        disables: RefCell<VecDeque<i32>>,
        events: RefCell<VecDeque<bool>>,
    }

    impl InterruptOps for &FakePort {
        fn fd(&self, queue: QueueId) -> RawFd {
            self.fds[usize::from(queue)]
        }

        fn control(&self, queue: QueueId, _: RawFd, op: u32) -> Result<()> {
            self.registrations.borrow_mut().push((queue, op));
            if op == ffi::RTE_INTR_EVENT_ADD && self.fail_add == Some(queue) {
                return Err(Errno::EIO);
            }
            Ok(())
        }

        fn enable(&mut self, queue: QueueId) -> Result<()> {
            self.enables.borrow_mut().push(queue);
            Ok(())
        }

        fn disable(&mut self, _: QueueId) -> Result<()> {
            let ret = self
                .disables
                .borrow_mut()
                .pop_front()
                .expect("unexpected disable");
            check_negative_errno(ret)
        }

        fn dispatch(&self, _: RawFd) -> Result<bool> {
            Ok(self.events.borrow_mut().pop_front().unwrap_or(false))
        }
    }

    #[test]
    fn mlx5_bus_driver_names_use_completion_channels() {
        for driver in [c"mlx5_pci", c"mlx5_auxiliary"] {
            assert!(matches!(
                Policy::for_driver(driver),
                Some(Policy::Completion)
            ));
        }
        assert!(Policy::for_driver(c"mlx5_unknown").is_none());
    }

    #[test]
    fn only_multiqueue_ports_share_control_lock() {
        assert!(NativePort::new(0, 1).lock_control().is_none());

        let port = NativePort::new(0, 2);
        let peer = port.clone();
        let _guard = port.lock_control().unwrap();
        assert!(matches!(
            peer.control_lock.as_ref().unwrap().try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
    }

    #[test]
    fn nested_epoll_dispatches_repeated_external_notifications() -> crate::Result<()> {
        use nix::libc;
        use nix::sys::epoll::{EpollEvent, EpollFlags};
        use nix::sys::eventfd::{EfdFlags, EventFd};

        let port = NativePort::new(0, 1);
        let notification = EventFd::from_flags(EfdFlags::EFD_NONBLOCK)?;
        let mut event: ffi::rte_epoll_event = unsafe { std::mem::zeroed() };
        event.epdata.event = (libc::EPOLLIN | libc::EPOLLET) as u32;
        let inner = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
        let outer = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
        // The executor watches a duplicate while DPDK operates on the original.
        let watched = inner.0.try_clone()?;
        outer.add(&watched, EpollEvent::new(EpollFlags::EPOLLIN, 0))?;
        let epfd = inner.0.as_raw_fd();
        let fd = notification.as_raw_fd();
        // DPDK retains the event address until DEL. No callback reads this external fd.
        check_negative_errno(unsafe {
            ffi::rte_epoll_ctl(epfd, libc::EPOLL_CTL_ADD, fd, &mut event)
        })?;
        let mut ready = [EpollEvent::empty()];
        for _ in 0..2 {
            assert_eq!(outer.wait(&mut ready, 0u8)?, 0);
            notification.write(1)?;
            assert_eq!(outer.wait(&mut ready, 100u16)?, 1);
            assert!(port.dispatch(epfd)?);
            assert_eq!(notification.read()?, 1);
            assert!(!port.dispatch(epfd)?);
        }
        check_negative_errno(unsafe {
            ffi::rte_epoll_ctl(epfd, libc::EPOLL_CTL_DEL, fd, &mut event)
        })?;
        Ok(())
    }

    #[test]
    fn invalid_descriptors_fail_before_registration() {
        for fds in [vec![4, 4], vec![4, -1]] {
            let port = FakePort {
                fds,
                ..Default::default()
            };
            assert!(Registration::register(0, 2, Policy::Mask, &port).is_err());
            assert!(port.registrations.borrow().is_empty());
        }
    }

    #[test]
    fn partial_registration_only_removes_successful_adds() {
        let port = FakePort {
            fds: vec![4, 5],
            fail_add: Some(1),
            ..Default::default()
        };
        assert!(Registration::register(0, 2, Policy::Completion, &port).is_err());
        assert_eq!(
            *port.registrations.borrow(),
            [
                (0, ffi::RTE_INTR_EVENT_ADD),
                (1, ffi::RTE_INTR_EVENT_ADD),
                (0, ffi::RTE_INTR_EVENT_DEL)
            ]
        );
    }

    #[test]
    fn timer_wake_then_late_completion_requires_another_poll() -> crate::Result<()> {
        let empty = -(Errno::EAGAIN as i32);
        let port = FakePort {
            fds: vec![4],
            disables: RefCell::new(VecDeque::from([empty])),
            ..Default::default()
        };
        let mut rx = Registration::register(0, 1, Policy::Completion, &port)?.remove(0);
        assert_eq!(rx.arm()?, ArmResult::Armed);
        rx.finish()?;

        // A completion can be pending even when epoll has no new edge.
        port.disables.borrow_mut().extend([0, empty, empty]);
        assert_eq!(rx.arm()?, ArmResult::Retry);
        assert_eq!(rx.arm()?, ArmResult::Armed);
        assert_eq!(*port.enables.borrow(), [0, 0]);
        port.events.borrow_mut().push_back(true);
        port.disables.borrow_mut().extend([0, empty, empty]);
        rx.finish()?;
        rx.unregister()?;
        assert!(port.disables.borrow().is_empty());
        Ok(())
    }

    #[test]
    fn maskable_queue_disables_on_drop_and_propagates_eagain() -> crate::Result<()> {
        let port = FakePort {
            fds: vec![4, 5],
            disables: RefCell::new(VecDeque::from([0, -(Errno::EAGAIN as i32)])),
            ..Default::default()
        };
        let mut queues = Registration::register(0, 2, Policy::Mask, &port)?;
        let mut rx = queues.pop().unwrap();
        assert_eq!(rx.arm()?, ArmResult::Armed);
        assert_eq!(rx.arm(), Err(Errno::EALREADY));
        drop(rx);
        let mut rx = queues.pop().unwrap();
        assert_eq!(rx.arm()?, ArmResult::Armed);
        assert_eq!(rx.unregister(), Err(Errno::EAGAIN));
        assert_eq!(
            port.registrations.borrow()[2..],
            [(1, ffi::RTE_INTR_EVENT_DEL), (0, ffi::RTE_INTR_EVENT_DEL)]
        );
        Ok(())
    }
}
