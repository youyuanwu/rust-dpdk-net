# dpdk-net-tonic

Axum and tonic gRPC adapters for DPDK's `!Send` TCP sockets. Local serving and
HTTP/2 channels use [http-local](../http-local/README.md); DPDK dialing and
native-transport bridges remain here.

- `axum::serve`: serve an axum `Router` over DPDK.
- `tonic::serve`: serve generated tonic services through `Routes`.
- `tonic::DpdkGrpcChannel`: local gRPC client; requires an `http` URI with an
  IP-literal host and explicit port.
- Optional `tls` feature: tonic-tls integration for native-transport bridges.

## Examples

### Server

Build `Routes` from your generated tonic services and pass them to this
[DpdkApp](../dpdk-net-util/README.md) runner. Replace the CPU, PCI address and
network settings with your deployment's values. The example also uses
`dpdk-net`, `dpdk-net-util`, `smoltcp` and `tonic` with its `router` feature.

```rust,no_run
use dpdk_net::{api::rte::eal::EalBuilder, socket::TcpListener};
use dpdk_net_util::DpdkApp;
use smoltcp::wire::Ipv4Address;
use tonic::service::Routes;

fn serve_grpc(routes: Routes) -> Result<(), Box<dyn std::error::Error>> {
    let _eal = EalBuilder::new()
        .core_list("0")
        .allow("0000:00:04.0")
        .init()?;
    DpdkApp::new()
        .eth_dev(0)
        .ip(Ipv4Address::new(10, 0, 0, 10))
        .gateway(Ipv4Address::new(10, 0, 0, 1))
        .run(move |ctx| {
            let routes = routes.clone();
            async move {
                let listener = TcpListener::bind(&ctx.reactor, 50051, 4096, 4096)
                    .expect("gRPC bind failed");
                dpdk_net_tonic::tonic::serve(listener, routes, std::future::pending::<()>())
                    .await
                    .expect("gRPC server failed");
            }
        });
    Ok(())
}
```

Replace `pending` with your shutdown signal to stop acceptance and drain active
connections, without a default deadline. Accept errors are returned. Use
`http-local` directly for a configured drain deadline; that requires a Tokio
runtime with its timer driver enabled.

### Client

Run inside a Tokio `LocalSet` with a polling, single-queue DPDK reactor. Pass the
returned channel to your generated tonic client's constructor.

```rust,no_run
use dpdk_net::runtime::ReactorHandle;
use dpdk_net_tonic::tonic::DpdkGrpcChannel;

async fn connect(reactor: &ReactorHandle) -> Result<DpdkGrpcChannel, Box<dyn std::error::Error>> {
    let uri = "http://10.0.0.1:50051".parse()?;
    Ok(DpdkGrpcChannel::connect(reactor, uri).await?)
}
```

Client dropping follows Hyper's lifetime semantics, not forced cancellation.

See [DPDK build requirements](../dpdk-net-sys/README.md) and the
[gRPC design guide](../docs/Design/Tonic.md).
