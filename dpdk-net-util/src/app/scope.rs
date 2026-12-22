//! The application LocalSet ends before its worker's network driver.

use super::group::WorkerGroup;
use crate::WorkerContext;
use dpdk_net::runtime::ReactorHandle;
use std::future::Future;
use tokio::task::{LocalSet, yield_now};

/// Last owner of the worker's cleanup obligation, not necessarily the last
/// reactor handle. This guard must survive both the LocalSet and the drain barrier.
struct SocketScope(ReactorHandle);

impl Drop for SocketScope {
    fn drop(&mut self) {
        // Even a drained worker can buffer RX or replies while peers finish.
        // Release both batches before an escaped handle outlives the port.
        self.0.abort_sockets();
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
        // Keep local tasks running while another worker's callback still needs them.
        group.application_finished().await
    })
    .await?;
    // Dropping tasks retires their sockets before we check for escaped handles.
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
    group.worker_drained().await
}
