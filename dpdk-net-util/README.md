# dpdk-net-util

Application utilities for [dpdk-net](../dpdk-net/README.md): `DpdkApp`,
`WorkerContext`, local HTTP clients/pooling and TCP/UDP bridges to OS threads.
HTTP protocol handling delegates to [http-local](../http-local/README.md).

## Example

Initialize EAL and run a greeting server on one lcore. Replace the CPU, PCI
address and network settings with your deployment's values. This example also
uses `dpdk-net`, `smoltcp` and `futures-util` with its `io` feature.

```rust,no_run
use dpdk_net::{api::rte::eal::EalBuilder, socket::TcpListener};
use dpdk_net_util::DpdkApp;
use futures_util::io::AsyncWriteExt;
use smoltcp::wire::Ipv4Address;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _eal = EalBuilder::new()
        .core_list("0")
        .allow("0000:00:04.0")
        .init()?;

    DpdkApp::new()
        .eth_dev(0)
        .ip(Ipv4Address::new(10, 0, 0, 10))
        .gateway(Ipv4Address::new(10, 0, 0, 1))
        .run(|ctx| async move {
            let mut listener = TcpListener::bind(&ctx.reactor, 8080, 4096, 4096)
                .expect("TCP bind failed");
            loop {
                let mut stream = listener.accept().await.expect("TCP accept failed");
                stream.write_all(b"Hello from DPDK!\n").await.expect("TCP write failed");
                stream.close().await.expect("TCP close failed");
            }
        });
    Ok(())
}
```

`DpdkApp` keeps each worker's reactor polling until its closure returns. Its
default Tokio runtime has no timer driver; timer-dependent operations need a
timer-enabled runtime.

For OS-thread access, create `DpdkBridge::pair()`, register workers with
`bridge_workers.spawn(&ctx.reactor)` and keep those lcores running. Bridge
handles are `Send + Sync`; local sockets are not. See
[bridge usage](src/bridge/mod.rs) and [DPDK build requirements](../dpdk-net-sys/README.md).
