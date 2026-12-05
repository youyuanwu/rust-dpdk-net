//! gRPC server for dpdk-net.
//!
//! Thin wrapper over [`http_local::tonic::serve`] using a DPDK listener.

use dpdk_net::socket::{ListenError, TcpListener};
use http_local::ServeError;
use tonic::service::Routes;
use tracing::info;

use std::future::Future;

/// Serve tonic gRPC services on a dpdk-net [`TcpListener`].
///
/// Delegates acceptance, HTTP handling and task ownership to
/// [`http_local::tonic::serve`].
///
/// Shutdown stops acceptance and drains existing connections without an
/// implicit deadline. Accept and connection-task failures are returned.
pub async fn serve(
    listener: TcpListener,
    routes: Routes,
    shutdown: impl Future<Output = ()>,
) -> Result<(), ServeError<ListenError>> {
    info!("Tonic gRPC server starting");
    let result = http_local::tonic::serve(listener, routes)
        .with_graceful_shutdown(shutdown)
        .await;
    info!("Tonic gRPC server stopped");
    result
}
