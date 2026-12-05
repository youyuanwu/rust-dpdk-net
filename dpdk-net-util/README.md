# dpdk-net-util

Application utilities for [dpdk-net](../dpdk-net/README.md): `DpdkApp`,
`WorkerContext`, local HTTP clients/pooling and TCP/UDP bridges to OS threads.
HTTP protocol handling delegates to [http-local](../http-local/README.md).

## Examples

### Application runner

Initialize EAL first, then run a greeting server. Replace the network settings
with your deployment's values.

```rust,no_run
use dpdk_net::socket::TcpListener;
use dpdk_net_util::DpdkApp;
use smoltcp::wire::Ipv4Address;

fn run() {
    DpdkApp::new()
        .eth_dev(0)
        .ip(Ipv4Address::new(10, 0, 0, 10))
        .gateway(Ipv4Address::new(10, 0, 0, 1))
        .run(|ctx| async move {
            let mut listener = TcpListener::bind(&ctx.reactor, 8080, 4096, 4096)
                .expect("TCP bind failed");
            loop {
                let stream = listener.accept().await.expect("TCP accept failed");
                stream.send(b"Hello from DPDK!\n").await.expect("TCP send failed");
                stream.close().await.expect("TCP close failed");
            }
        });
}
```

### HTTP client

Run this HTTP request inside a Tokio `LocalSet` with a polling, single-queue
DPDK reactor. The example also uses `bytes`, `dpdk-net`, `smoltcp` and
`http-body-util` for an empty request body.

```rust,no_run
use bytes::Bytes;
use dpdk_net::runtime::ReactorHandle;
use dpdk_net_util::DpdkHttpClient;
use http_body_util::Empty;
use smoltcp::wire::IpAddress;

async fn get(reactor: &ReactorHandle) -> Result<(), Box<dyn std::error::Error>> {
    let client = DpdkHttpClient::new(reactor.clone());
    let mut connection = client.connect(IpAddress::v4(10, 0, 0, 1), 8080, 0).await?;
    let request = hyper::Request::get("/")
        .header("Host", "10.0.0.1:8080")
        .body(Empty::<Bytes>::new())?;
    let response = connection.send_request(request).await?;
    println!("Status: {}", response.status());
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
