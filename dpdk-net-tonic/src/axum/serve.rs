//! HTTP server for axum with dpdk-net transport.
//!
//! Provides [`serve`] for running an axum [`Router`] on a dpdk-net
//! [`TcpListener`], bypassing `axum::serve()` to avoid `Send` bounds.
//!
//! # Why not `axum::serve()`?
//!
//! dpdk-net sockets use `Rc<RefCell<...>>` internally, making them `!Send`.
//! Standard `axum::serve()` requires `Send` streams. This module uses
//! `http-local` for protocol handling and local connection execution.

use axum::Router;
use dpdk_net::socket::{ListenError, TcpListener};
use http_local::ServeError;
use tracing::info;

use std::future::Future;

/// Serve an axum [`Router`] on a dpdk-net [`TcpListener`].
///
/// Accepts connections and serves each one using hyper's auto-detection
/// (HTTP/1.1 or HTTP/2 cleartext). Uses `http-local` to handle
/// `!Send` futures from dpdk-net's socket types.
///
/// Shutdown stops acceptance and drains existing connections, following the
/// shared server's axum-like defaults with no implicit drain deadline.
/// Accept and connection-task failures are returned instead of retried.
/// Use [`http_local::axum::serve`] directly for an explicit shutdown deadline,
/// with a Tokio runtime whose timer driver is enabled.
///
/// # Example
///
/// Initialize EAL before starting `DpdkApp`.
///
/// ```no_run
/// use dpdk_net_util::{DpdkApp, WorkerContext};
/// use dpdk_net_tonic::axum::serve;
/// use dpdk_net::socket::TcpListener;
/// use axum::{Router, routing::get};
/// use smoltcp::wire::Ipv4Address;
///
/// let app = Router::new().route("/", get(|| async { "Hello!" }));
///
/// DpdkApp::new()
///     .eth_dev(0)
///     .ip(Ipv4Address::new(10, 0, 0, 10))
///     .gateway(Ipv4Address::new(10, 0, 0, 1))
///     .run(move |ctx: WorkerContext| {
///         let app = app.clone();
///         async move {
///             let listener = TcpListener::bind(&ctx.reactor, 8080, 4096, 4096).unwrap();
///             serve(listener, app, std::future::pending::<()>())
///                 .await
///                 .expect("Axum server failed");
///         }
///     });
/// ```
pub async fn serve(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
) -> Result<(), ServeError<ListenError>> {
    info!("Axum server starting");
    let result = http_local::axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await;
    info!("Axum server stopped");
    result
}
