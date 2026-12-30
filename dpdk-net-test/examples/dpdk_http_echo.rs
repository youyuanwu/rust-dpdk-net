//! Two-queue HTTP echo server for the isolated KVM test network.

use clap::Parser;
use dpdk_net::api::rte::eal::EalBuilder;
use dpdk_net::socket::TcpListener;
use dpdk_net_test::app::http_server::{Http1Server, echo_service};
use dpdk_net_test::manual::tcp::get_pci_addr;
use dpdk_net_util::DpdkApp;
use smoltcp::wire::Ipv4Address;
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
struct Args {
    interface: String,
    ip: Ipv4Address,
}

fn main() {
    tracing_subscriber::fmt().with_ansi(false).init();
    let args = Args::parse();
    let pci = get_pci_addr(&args.interface).expect("missing DPDK data NIC");
    let _eal = EalBuilder::new()
        .allow(&pci)
        .core_list("0,1")
        .init()
        .expect("failed to initialize EAL");

    let cancel = CancellationToken::new();
    let shutdown = cancel.clone();
    ctrlc::set_handler(move || shutdown.cancel()).expect("failed to install shutdown handler");
    DpdkApp::new()
        .ip(args.ip)
        .gateway(Ipv4Address::new(10, 0, 1, 1))
        .run(move |ctx| {
            let cancel = cancel.clone();
            async move {
                let listener = TcpListener::bind(&ctx.reactor, 8080, 16384, 16384)
                    .expect("failed to bind HTTP listener");
                Http1Server::new(listener, cancel, echo_service, ctx.queue_id as usize, 8080)
                    .run()
                    .await;
            }
        });
}
