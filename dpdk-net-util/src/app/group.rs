//! Lcore launch, group barriers and failure propagation.

use super::setup::{Network, PreparedWorkers};
use crate::WorkerContext;
use std::future::Future;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tracing::error;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Running,
    Draining,
    Finished,
    Failed,
}

struct Stage {
    phase: Phase,
    remaining: usize,
}

/// Each worker arrives exactly once at startup, callback completion and
/// drain completion. Failure releases the barrier even on a partial launch.
struct Lifecycle {
    workers: usize,
    stage: watch::Sender<Stage>,
}

impl Lifecycle {
    fn new(workers: usize) -> Self {
        Self {
            workers,
            stage: watch::Sender::new(Stage {
                phase: Phase::Starting,
                remaining: workers,
            }),
        }
    }

    async fn arrive(&self, expected: Phase) -> dpdk_net::Result<()> {
        self.stage.send_if_modified(|stage| {
            if stage.phase == Phase::Failed {
                return false;
            }
            assert!(
                stage.phase == expected,
                "Worker arrived at the wrong group barrier"
            );
            stage.remaining -= 1;
            if stage.remaining != 0 {
                return false;
            }
            stage.phase = match expected {
                Phase::Starting => Phase::Running,
                Phase::Running => Phase::Draining,
                Phase::Draining => Phase::Finished,
                Phase::Finished | Phase::Failed => unreachable!(),
            };
            stage.remaining = self.workers;
            true
        });
        let mut receiver = self.stage.subscribe();
        let next = receiver.wait_for(|stage| stage.phase != expected).await?;
        if next.phase == Phase::Failed {
            return Err("Cancelled after worker failure".into());
        }
        Ok(())
    }

    fn fail(&self) {
        self.stage.send_replace(Stage {
            phase: Phase::Failed,
            remaining: 0,
        });
    }
}

pub(super) struct WorkerGroup {
    pub(super) network: Network,
    lifecycle: Lifecycle,
    failure: Mutex<Option<String>>,
}

impl WorkerGroup {
    pub(super) fn run<F, Fut>(prepared: PreparedWorkers, server: F) -> dpdk_net::Result<()>
    where
        F: Fn(WorkerContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let (network, mut workers) = prepared.prepare()?;
        let main = workers
            .iter()
            .position(|worker| worker.lcore.is_main())
            .ok_or("Main lcore is missing from the worker group")?;
        let group = Arc::new(Self {
            network,
            lifecycle: Lifecycle::new(workers.len()),
            failure: Mutex::new(None),
        });
        let main = workers.remove(main);
        let server = Arc::new(server);
        let mut launched = Vec::with_capacity(workers.len());
        for worker in workers {
            let lcore = worker.lcore;
            let worker_group = group.clone();
            let server = server.clone();
            if let Err(cause) = lcore.launch(move || worker.run(&worker_group, &*server)) {
                group.fail(cause.to_string());
                break;
            }
            launched.push(lcore);
        }
        if group.lifecycle.stage.borrow().phase != Phase::Failed {
            main.run(&group, &*server);
        }
        // Never wait on an unrelated lcore whose launch returned EBUSY.
        for lcore in launched {
            lcore.wait();
        }
        let failure = group
            .failure
            .lock()
            .expect("Worker failure lock poisoned")
            .take();
        match failure {
            Some(message) => Err(message.into()),
            None => Ok(()),
        }
    }

    pub(super) async fn ready(&self) -> dpdk_net::Result<()> {
        self.lifecycle.arrive(Phase::Starting).await
    }

    pub(super) async fn application_finished(&self) -> dpdk_net::Result<()> {
        self.lifecycle.arrive(Phase::Running).await
    }

    pub(super) async fn worker_drained(&self) -> dpdk_net::Result<()> {
        self.lifecycle.arrive(Phase::Draining).await
    }

    pub(super) fn drained(&self) -> bool {
        self.lifecycle.stage.borrow().phase == Phase::Finished
    }

    pub(super) async fn cancelled(&self) {
        let mut receiver = self.lifecycle.stage.subscribe();
        receiver
            .wait_for(|stage| stage.phase == Phase::Failed)
            .await
            .expect("Worker group holds the lifecycle sender");
    }

    pub(super) fn fail(&self, message: String) {
        error!(%message, "Application worker group failed");
        let mut failure = self.failure.lock().expect("Worker failure lock poisoned");
        match &mut *failure {
            Some(existing) => {
                existing.push_str("; ");
                existing.push_str(&message);
            }
            None => *failure = Some(message),
        }
        drop(failure);
        self.lifecycle.fail();
        self.network.close_admission();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    #[test]
    fn each_phase_waits_for_all_workers_before_releasing_early_arrivals() {
        let lifecycle = Lifecycle::new(2);
        let mut cx = Context::from_waker(Waker::noop());
        for phase in [Phase::Starting, Phase::Running, Phase::Draining] {
            let mut first = pin!(lifecycle.arrive(phase));
            assert!(first.as_mut().poll(&mut cx).is_pending());
            let last = pin!(lifecycle.arrive(phase));
            assert!(matches!(last.poll(&mut cx), Poll::Ready(Ok(()))));
            assert!(matches!(first.poll(&mut cx), Poll::Ready(Ok(()))));
        }
        assert!(lifecycle.stage.borrow().phase == Phase::Finished);
    }

    #[test]
    fn failed_launch_releases_waiters_and_rejects_late_arrivals() {
        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Release);
            }
        }

        let lifecycle = Lifecycle::new(3);
        let signaled = Arc::new(Flag(AtomicBool::new(false)));
        let waker = Waker::from(signaled.clone());
        let mut cx = Context::from_waker(&waker);
        let mut first = pin!(lifecycle.arrive(Phase::Starting));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        lifecycle.fail();
        assert!(signaled.0.load(Ordering::Acquire));
        assert!(matches!(first.poll(&mut cx), Poll::Ready(Err(_))));
        let late = pin!(lifecycle.arrive(Phase::Starting));
        assert!(matches!(late.poll(&mut cx), Poll::Ready(Err(_))));
    }
}
