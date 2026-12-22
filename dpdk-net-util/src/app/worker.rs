//! One lcore's current-thread runtime and application/network scheduling loop.

mod polling;
mod rx_interrupt;

use super::coordination::Coordination;
use super::runner::SharedState;
use crate::WorkerContext;
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::device::{ArpFanout, DpdkDevice, Ipv4FragmentDispatch};
use dpdk_net::runtime::{Reactor, ReactorHandle};
use polling::PollDriver;
pub use polling::PollMode;
pub(super) use rx_interrupt::Interrupt;
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::task::{Context, Poll};
use tokio::runtime::Builder;
use tokio::task::{LocalSet, yield_now};
use tokio::time::Instant;
use tracing::debug;

/// Only these resources move to the lcore. Its Tokio runtime, reactor and
/// application tasks are constructed locally and never cross threads.
pub(super) struct WorkerResources {
    pub(super) lcore: Lcore,
    pub(super) queue: u16,
    pub(super) arp: Option<ArpFanout>,
    pub(super) fragments: Option<Ipv4FragmentDispatch>,
    pub(super) interrupt: Option<Interrupt>,
}

struct CancelOnEarlyExit<'a>(&'a SharedState);

impl Drop for CancelOnEarlyExit<'_> {
    fn drop(&mut self) {
        if !self.0.coordination.drained() {
            self.0.cancel();
        }
    }
}

impl WorkerResources {
    pub(super) fn run<Fut>(
        self,
        shared: &SharedState,
        server: &impl Fn(WorkerContext) -> Fut,
    ) -> i32
    where
        Fut: Future<Output = ()>,
    {
        let queue = self.queue;
        // Never unwind across the DPDK C lcore callback.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_local(shared, server)
        }));
        let message = match result {
            Ok(Ok(())) => return 0,
            Ok(Err(error)) => format!("Port {} queue {queue}: {error}", shared.network.port_id),
            Err(payload) => {
                let reason = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("non-string panic payload");
                format!("Worker {queue} panicked: {reason}")
            }
        };
        shared.fail(message);
        -1
    }

    fn run_local<Fut>(
        self,
        shared: &SharedState,
        server: &impl Fn(WorkerContext) -> Fut,
    ) -> dpdk_net::Result<()>
    where
        Fut: Future<Output = ()>,
    {
        let queue_id = self.queue;
        let lcore = self.lcore;
        if Lcore::current() != Some(lcore) {
            return Err(format!("Worker {queue_id} must run on lcore {}", lcore.id()).into());
        }
        debug!(queue_id, lcore_id = lcore.id(), "Worker starting");
        let reactor = shared
            .network
            .create_reactor(queue_id, self.arp, self.fragments);
        let ctx = WorkerContext {
            lcore,
            queue_id,
            socket_id: lcore.socket_id(),
            reactor: reactor.handle(),
        };
        let mut builder = Builder::new_current_thread();
        if self.interrupt.is_some() {
            builder.enable_io().enable_time();
        }
        let runtime = builder.build()?;
        // Runtime drop waits for blocking tasks that may depend on a peer's
        // cancellation. Signal the group first on both errors and unwinding.
        let _cancel = CancelOnEarlyExit(shared);
        runtime.block_on(async {
            let worker = WorkerRuntime {
                reactor,
                driver: PollDriver::new(self.interrupt)?,
                coordination: &shared.coordination,
            };
            worker.run(ctx, server).await
        })?;
        debug!(queue_id, "Worker finished");
        Ok(())
    }
}

/// One scheduling loop for all polling modes. The reactor outlives the
/// application tasks so it can still transmit resets and finish TCP closes.
struct WorkerRuntime<'a> {
    reactor: Reactor<DpdkDevice>,
    driver: PollDriver,
    coordination: &'a Coordination,
}

impl WorkerRuntime<'_> {
    async fn run<Fut>(
        mut self,
        ctx: WorkerContext,
        server: &impl Fn(WorkerContext) -> Fut,
    ) -> dpdk_net::Result<()>
    where
        Fut: Future<Output = ()>,
    {
        let work = run_application(self.coordination, ctx, server);
        let result = self.drive(work).await;
        let close = self.driver.close();
        if let (Err(cause), Err(cleanup)) = (&result, &close) {
            return Err(format!("{cause}; {cleanup}").into());
        }
        result.and(close)
    }

    async fn drive(
        &mut self,
        work: impl Future<Output = dpdk_net::Result<()>>,
    ) -> dpdk_net::Result<()> {
        // No application callback may run until every queue has passed its probe.
        self.driver.probe()?;
        self.coordination.ready().await?;
        let handle = self.reactor.handle();
        let mut cancelled = pin!(self.coordination.cancelled());
        let mut work = pin!(work);
        poll_fn(|cx| self.poll_turn(cx, &handle, work.as_mut(), cancelled.as_mut())).await
    }

    /// Run one scheduling turn with the same waker for application and network
    /// work. Only self-wake when the worker should poll again without parking.
    fn poll_turn(
        &mut self,
        cx: &mut Context<'_>,
        handle: &ReactorHandle,
        work: Pin<&mut impl Future<Output = dpdk_net::Result<()>>>,
        cancelled: Pin<&mut impl Future<Output = ()>>,
    ) -> Poll<dpdk_net::Result<()>> {
        // Finish the previous wait even if cancellation is what woke us.
        self.driver.resume(cx)?;
        if self.coordination.is_cancelled() {
            return Poll::Ready(Err("Cancelled after worker failure".into()));
        }
        if handle.group_closed() && !self.coordination.drained() {
            return Poll::Ready(Err("Socket group closed unexpectedly".into()));
        }
        // A local write followed by Pending must get an egress turn before parking.
        if let Poll::Ready(result) = work.poll(cx) {
            return Poll::Ready(result);
        }
        let progress = self.reactor.poll_turn(Instant::now().into_std().into());
        if self
            .driver
            .poll_idle(cx, &mut self.reactor, progress || handle.is_shutdown())?
            .is_ready()
            || cancelled.poll(cx).is_ready()
        {
            cx.waker().wake_by_ref();
        }
        Poll::Pending
    }
}

/// The worker drives this future alongside the reactor, including while the
/// application is waiting for peers or draining sockets.
pub(super) async fn run_application<Fut>(
    coordination: &Coordination,
    ctx: WorkerContext,
    server: &impl Fn(WorkerContext) -> Fut,
) -> dpdk_net::Result<()>
where
    Fut: Future<Output = ()>,
{
    let queue = ctx.queue_id;
    let sockets = SocketCleanup(ctx.reactor.clone());
    let app = LocalSet::new();
    app.run_until(async {
        server(ctx).await;
        // Keep local tasks running while another worker's callback still needs them.
        coordination.application_finished().await
    })
    .await?;
    // Dropping tasks retires their sockets before we check for escaped handles.
    drop(app);
    sockets.drain(queue).await?;
    coordination.worker_drained().await
}

/// Outlives both the LocalSet and the drain barrier, but not necessarily
/// every reactor handle.
struct SocketCleanup(ReactorHandle);

impl SocketCleanup {
    async fn drain(&self, queue: u16) -> dpdk_net::Result<()> {
        self.0.shutdown_sockets();
        while self.0.cleanup_pending() {
            yield_now().await;
        }
        let retained = self.0.socket_count();
        if retained != 0 {
            return Err(format!(
                "Worker {queue} retained {retained} sockets after local task cancellation"
            )
            .into());
        }
        Ok(())
    }
}

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        // Even a drained worker can buffer RX or replies while peers finish.
        // Release both batches before an escaped handle outlives the port.
        self.0.abort_sockets();
    }
}
