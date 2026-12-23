//! Tokio readiness and timers for `dpdk_net::runtime::NetworkPoller`.

use ::tokio::io::Interest;
use ::tokio::io::unix::AsyncFd;
use ::tokio::time::{Sleep, sleep_until};
use dpdk_net::runtime::{FdNotifier, Runtime};
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::task::{Context, Poll};
use std::time::Instant;

/// Register inside a Tokio runtime with I/O and time enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioRuntime;

/// Watches a duplicate of the queue's private descriptor, never the PMD fd.
pub struct TokioFdNotifier(AsyncFd<OwnedFd>);

impl Runtime for TokioRuntime {
    type Notifier = TokioFdNotifier;
    type Timer = Sleep;

    fn now(&self) -> Instant {
        ::tokio::time::Instant::now().into_std()
    }

    fn register(&self, fd: BorrowedFd<'_>) -> io::Result<Self::Notifier> {
        let owned = fd.try_clone_to_owned()?;
        // SAFETY: AsyncFd exclusively owns this duplicate until deregistration.
        let fd = unsafe { AsyncFd::register_with_interest(owned, Interest::READABLE) }?;
        Ok(TokioFdNotifier(fd))
    }

    fn sleep_until(&self, deadline: Instant) -> Sleep {
        sleep_until(deadline.into())
    }
}

impl FdNotifier for TokioFdNotifier {
    fn poll_readable(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.poll_read_ready(cx).map_ok(drop)
    }

    fn acknowledge(
        &mut self,
        cx: &mut Context<'_>,
        drain: impl FnOnce() -> dpdk_net::Result<()>,
    ) -> dpdk_net::Result<()> {
        // Capture the edge before draining so a newer notification survives.
        let readiness = self.0.poll_read_ready(cx);
        drain()?;
        if let Poll::Ready(mut guard) = readiness? {
            guard.clear_ready();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::tokio::time::timeout;
    use std::future::poll_fn;
    use std::io::{Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;
    use std::task::Waker;
    use std::time::Duration;

    #[::tokio::test]
    #[serial_test::serial(interrupt_fds)]
    async fn notifier_owns_its_registration_after_original_fd_closes() -> dpdk_net::Result<()> {
        let (reader, mut writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let mut notifier = TokioRuntime.register(reader.as_fd())?;
        drop(reader);
        writer.write_all(b"event")?;
        timeout(
            Duration::from_secs(1),
            poll_fn(|cx| notifier.poll_readable(cx)),
        )
        .await??;
        Ok(())
    }

    #[::tokio::test]
    #[serial_test::serial(interrupt_fds)]
    async fn rearm_after_rx_and_non_rx_wakes() -> dpdk_net::Result<()> {
        let (mut reader, mut writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let mut notifier = TokioRuntime.register(reader.as_fd())?;
        let mut cx = Context::from_waker(Waker::noop());
        for packets in [0, 1, 1] {
            assert!(notifier.poll_readable(&mut cx).is_pending());
            if packets != 0 {
                writer.write_all(b"x")?;
                timeout(
                    Duration::from_secs(1),
                    poll_fn(|cx| notifier.poll_readable(cx)),
                )
                .await??;
                // Failed drains must not discard the observed readiness.
                assert!(
                    notifier
                        .acknowledge(&mut cx, || Err("drain failed".into()))
                        .is_err()
                );
                assert!(notifier.poll_readable(&mut cx)?.is_ready());
            }
            notifier.acknowledge(&mut cx, || {
                let mut buf = [0];
                match reader.read(&mut buf) {
                    Ok(n) => assert_eq!(n, packets),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => assert_eq!(packets, 0),
                    Err(e) => return Err(e.into()),
                }
                Ok(())
            })?;
        }
        drop(notifier);
        writer.write_all(b"x")?;
        reader.read_exact(&mut [0])?;
        Ok(())
    }
}
