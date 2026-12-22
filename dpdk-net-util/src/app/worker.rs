//! One lcore's current-thread runtime and application/network scheduling loop.

use super::{group::WorkerGroup, polling::PollDriver, scope, setup::Worker};
use crate::WorkerContext;
use dpdk_net::device::DpdkDevice;
use dpdk_net::runtime::Reactor;
use std::future::{Future, poll_fn};
use std::pin::pin;
use std::task::Poll;
use tokio::runtime::Builder;
use tokio::time::Instant;
use tracing::debug;

impl Worker {
    pub(super) fn run<Fut>(self, group: &WorkerGroup, server: &impl Fn(WorkerContext) -> Fut) -> i32
    where
        Fut: Future<Output = ()>,
    {
        let queue = self.queue;
        // Never unwind across the DPDK C lcore callback.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_local(group, server)
        }));
        let message = match result {
            Ok(Ok(())) => return 0,
            Ok(Err(error)) => format!("Port {} queue {queue}: {error}", group.network.port_id),
            Err(payload) => {
                let reason = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("non-string panic payload");
                format!("Worker {queue} panicked: {reason}")
            }
        };
        group.fail(message);
        -1
    }

    fn run_local<Fut>(
        self,
        group: &WorkerGroup,
        server: &impl Fn(WorkerContext) -> Fut,
    ) -> dpdk_net::Result<()>
    where
        Fut: Future<Output = ()>,
    {
        let queue_id = self.queue;
        let lcore = self.lcore;
        debug!(queue_id, lcore_id = lcore.id(), "Worker starting");
        let reactor = group.network.reactor(queue_id, self.arp, self.fragments);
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
        runtime.block_on(async {
            let driver = PollDriver::new(self.interrupt)?;
            let worker = WorkerRuntime { reactor, driver };
            worker.run(group, scope::run(group, ctx, server)).await
        })?;
        debug!(queue_id, "Worker finished");
        Ok(())
    }
}

struct WorkerRuntime {
    reactor: Reactor<DpdkDevice>,
    driver: PollDriver,
}

impl WorkerRuntime {
    async fn run(
        mut self,
        group: &WorkerGroup,
        work: impl Future<Output = dpdk_net::Result<()>>,
    ) -> dpdk_net::Result<()> {
        let result = self.drive(group, work).await;
        let close = self.driver.close();
        if let (Err(cause), Err(cleanup)) = (&result, &close) {
            return Err(format!("{cause}; {cleanup}").into());
        }
        result.and(close)
    }

    async fn drive(
        &mut self,
        group: &WorkerGroup,
        work: impl Future<Output = dpdk_net::Result<()>>,
    ) -> dpdk_net::Result<()> {
        self.driver.probe()?;
        group.ready().await?;
        let handle = self.reactor.handle();
        let mut cancelled = pin!(group.cancelled());
        let mut work = pin!(work);
        poll_fn(|cx| {
            self.driver.resume(cx)?;
            if cancelled.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Err("Cancelled after worker failure".into()));
            }
            if (handle.tcp_group_closed() || handle.udp_group_closed()) && !group.drained() {
                return Poll::Ready(Err("Socket group closed unexpectedly".into()));
            }
            // A local write followed by Pending must get an egress turn before parking.
            if let Poll::Ready(result) = work.as_mut().poll(cx) {
                return Poll::Ready(result);
            }
            let progress = self.reactor.poll_turn(Instant::now().into_std().into());
            self.driver
                .poll_idle(cx, &mut self.reactor, progress || handle.is_shutdown())?;
            Poll::Pending
        })
        .await
    }
}
