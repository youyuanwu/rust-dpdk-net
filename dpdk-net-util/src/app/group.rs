//! Lcore launch, group barriers and failure propagation.

use super::setup::{Network, PreparedWorkers};
use crate::WorkerContext;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;
use tracing::error;

// Barrier::wait is not cancel-safe. Each barrier is used once, and cancellation
// permanently ends the group, so no future wait can reuse a cancelled arrival.
async fn wait_for_workers(
    barrier: &Barrier,
    cancellation: &CancellationToken,
) -> dpdk_net::Result<()> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err("Cancelled after worker failure".into()),
        _ = barrier.wait() => Ok(()),
    }
}

/// Coordinates one port's lcores. Cancellation releases waiters even if a
/// worker never launched; diagnostics are collected until all launched lcores join.
pub(super) struct WorkerGroup {
    pub(super) network: Network,
    ready: Barrier,
    applications_done: Barrier,
    workers_drained: Barrier,
    drained: AtomicBool,
    // Polling CancellationToken takes a mutex. Active workers only need a
    // flag; parked workers and barrier waiters also need a notification.
    cancelling: AtomicBool,
    cancellation: CancellationToken,
    failure: Mutex<Option<String>>,
}

impl WorkerGroup {
    pub(super) fn new(network: Network, workers: usize) -> Self {
        Self {
            network,
            ready: Barrier::new(workers),
            applications_done: Barrier::new(workers),
            workers_drained: Barrier::new(workers),
            drained: AtomicBool::new(false),
            cancelling: AtomicBool::new(false),
            cancellation: CancellationToken::new(),
            failure: Mutex::new(None),
        }
    }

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
        let group = Arc::new(Self::new(network, workers.len()));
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
        if !group.is_cancelled() {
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
        wait_for_workers(&self.ready, &self.cancellation).await
    }

    pub(super) async fn application_finished(&self) -> dpdk_net::Result<()> {
        wait_for_workers(&self.applications_done, &self.cancellation).await
    }

    pub(super) async fn worker_drained(&self) -> dpdk_net::Result<()> {
        wait_for_workers(&self.workers_drained, &self.cancellation).await?;
        // Any worker can leave first. Publish completion before its socket
        // scope closes shared admission, not just on the barrier leader.
        self.drained.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn drained(&self) -> bool {
        self.drained.load(Ordering::Acquire)
    }

    /// Signal peers even when unwinding has not yet reached the panic handler
    /// that records the error in `fail`.
    pub(super) fn cancel(&self) {
        self.cancelling.store(true, Ordering::Release);
        self.cancellation.cancel();
        self.network.close_admission();
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelling.load(Ordering::Acquire)
    }

    pub(super) async fn cancelled(&self) {
        self.cancellation.cancelled().await;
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
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::pin;
    use std::task::{Context, Poll, Wake, Waker};

    #[test]
    fn failed_launch_releases_waiters_and_rejects_late_arrivals() {
        struct Flag(AtomicBool);
        impl Wake for Flag {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Release);
            }
        }

        let ready = Barrier::new(2);
        let cancellation = CancellationToken::new();
        let signaled = Arc::new(Flag(AtomicBool::new(false)));
        let waker = Waker::from(signaled.clone());
        let mut cx = Context::from_waker(&waker);
        let mut first = pin!(wait_for_workers(&ready, &cancellation));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        cancellation.cancel();
        assert!(signaled.0.load(Ordering::Acquire));
        assert!(matches!(first.poll(&mut cx), Poll::Ready(Err(_))));
        let late = pin!(wait_for_workers(&ready, &cancellation));
        assert!(matches!(late.poll(&mut cx), Poll::Ready(Err(_))));
    }
}
