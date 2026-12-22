//! The application LocalSet ends before its worker's network driver.

use super::group::WorkerGroup;
use crate::WorkerContext;
use dpdk_net::runtime::ReactorHandle;
use std::future::Future;
use tokio::task::{LocalSet, yield_now};

struct SocketScope(ReactorHandle);

impl Drop for SocketScope {
    fn drop(&mut self) {
        if !self.0.is_shutdown() || self.0.cleanup_pending() || self.0.socket_count() != 0 {
            self.0.abort_sockets();
        }
    }
}

pub(super) async fn run<Fut>(
    group: &WorkerGroup,
    ctx: WorkerContext,
    server: &impl Fn(WorkerContext) -> Fut,
) -> dpdk_net::Result<()>
where
    Fut: Future<Output = ()>,
{
    let queue = ctx.queue_id;
    let sockets = SocketScope(ctx.reactor.clone());
    let app = LocalSet::new();
    app.run_until(async {
        server(ctx).await;
        group.application_finished().await
    })
    .await?;
    drop(app);

    sockets.0.shutdown_sockets();
    while sockets.0.cleanup_pending() {
        yield_now().await;
    }
    let retained = sockets.0.socket_count();
    if retained != 0 {
        return Err(format!(
            "Worker {queue} retained {retained} sockets after local task cancellation"
        )
        .into());
    }
    drop(sockets);
    group.worker_drained().await
}
