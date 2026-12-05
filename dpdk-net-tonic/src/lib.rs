//! Axum and tonic gRPC integration for dpdk-net.
//!
//! Provides:
//! - [`axum::serve`] — Serve an axum `Router` on a dpdk-net `TcpListener`
//! - [`tonic::serve`] — Serve tonic gRPC `Routes` on a dpdk-net `TcpListener`
//! - [`tonic::DpdkGrpcChannel`] — `!Send` gRPC client channel over HTTP/2
//! - [`tonic::bridge`] — OS thread adapters for tonic's native transport APIs
//!
//! # Examples
//!
//! ## Server
//!
//! Pass routes built from generated tonic services to this application runner.
//! Replace the CPU, PCI address and network settings with your deployment's values.
//!
//! ```no_run
//! use dpdk_net::{api::rte::eal::EalBuilder, socket::TcpListener};
//! use dpdk_net_util::DpdkApp;
//! use smoltcp::wire::Ipv4Address;
//! use tonic::service::Routes;
//!
//! fn serve_grpc(routes: Routes) -> Result<(), Box<dyn std::error::Error>> {
//!     let _eal = EalBuilder::new()
//!         .core_list("0")
//!         .allow("0000:00:04.0")
//!         .init()?;
//!     DpdkApp::new()
//!         .eth_dev(0)
//!         .ip(Ipv4Address::new(10, 0, 0, 10))
//!         .gateway(Ipv4Address::new(10, 0, 0, 1))
//!         .run(move |ctx| {
//!             let routes = routes.clone();
//!             async move {
//!                 let listener = TcpListener::bind(&ctx.reactor, 50051, 4096, 4096)
//!                     .expect("gRPC bind failed");
//!                 dpdk_net_tonic::tonic::serve(listener, routes, std::future::pending::<()>())
//!                     .await
//!                     .expect("gRPC server failed");
//!             }
//!         });
//!     Ok(())
//! }
//! ```
//!
//! ## Client
//!
//! Run inside a Tokio `LocalSet` with a polling, single-queue DPDK reactor. Pass the
//! returned channel to your generated tonic client's constructor.
//!
//! ```no_run
//! use dpdk_net::runtime::ReactorHandle;
//! use dpdk_net_tonic::tonic::DpdkGrpcChannel;
//!
//! async fn connect(reactor: &ReactorHandle) -> Result<DpdkGrpcChannel, Box<dyn std::error::Error>> {
//!     let uri = "http://10.0.0.1:50051".parse()?;
//!     Ok(DpdkGrpcChannel::connect(reactor, uri).await?)
//! }
//! ```

pub mod axum;
pub mod tonic;
