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

### RX polling modes

`DpdkApp` defaults to `PollMode::Busy`. On Linux, opt into experimental
interrupt-assisted waiting with `PollMode::Interrupt` (first idle turn) or
`PollMode::Adaptive` (after consecutive idle turns):

```rust
use dpdk_net_util::{DpdkApp, PollMode};
use std::num::NonZeroU32;

let app = DpdkApp::new().poll_mode(PollMode::Adaptive {
    idle_poll_threshold: NonZeroU32::new(64).unwrap(),
});
```

The threshold is illustrative, not a tuned default. Waiting modes enable
Tokio I/O and timers and require independent RX interrupt vectors on every
queue. Both schedule a safety recheck after 10 ms if nothing else wakes the
worker, since an empty RX burst can hide queued packets.
Startup checks descriptors and probes enable/disable rather than matching
driver names. Verify wakeups and rearming on the target PMD; a successful
probe alone does not qualify the hardware. Applications must await work rather
than repeatedly yielding to let workers sleep. See the
[design and validation plan](../docs/Design/AdaptivePolling.md).

`eth_dev(port_id)` uses the same port for packets and notifications. When
a stacked PMD forwards interrupt configuration but exposes RX vectors on a
different port, describe that relationship independently of the polling mode:

```rust,no_run
use dpdk_net_util::{DeviceProfile, DpdkApp, PollMode};

// SAFETY: The caller has verified that the data port starts the notification
// port with matching queue IDs and guarantees exclusive use and no hot removal.
unsafe fn paired_app(data: u16, notifications: u16, mode: PollMode) -> DpdkApp {
    let device = unsafe { DeviceProfile::new(data).with_rx_interrupt_source(notifications) };
    DpdkApp::new().eth_dev(device).poll_mode(mode)
}
```

The data port owns queue setup, packet I/O and shutdown. Interrupt and
adaptive modes check the RX queue counts and run the optional
`DeviceProfile::with_validator` check after startup, before registration.
Busy polling skips both the check and registration.

Outside `DpdkApp`, use `dpdk_net_util::TokioRuntime` with the core
`dpdk_net::runtime::NetworkPoller` inside an I/O- and time-enabled Tokio
runtime. The [adapter](src/tokio.rs) owns a duplicate of the queue's readiness
descriptor and never spawns a background task.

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

`DpdkApp` owns worker-local tasks and sockets. Returning leaves them active until
all callbacks finish. Group shutdown then cancels local tasks and closes leftovers;
all reactors remain alive until TCP and buffered-TX cleanup finishes, without a
timeout. Await graceful work and drop socket handles before shutdown. Escaped
handles fail cleanup and retain their entries until dropped. The default Tokio
runtime has no timer driver.

For multi-queue TCP clients, pass an explicit profile, for example
`tcp_active_open_rss(RssProfile::new(c"net_virtio"))` on the qualified
QEMU/virtio backend. Use `with_validator` for extra deployment checks on
every readback. Mismatched profiles fail before worker launch.
See [RSS requirements and qualification](../docs/Design/TcpActiveOpen.md).

For fixed-peer multi-queue UDP clients, independently opt in with
`udp_client_rss(RssProfile::new(c"net_virtio"))` on that backend. Inside the callback,
use `UdpSocket::connect(&ctx.reactor, peer, 8, 8, 1472)` and its `send`/`recv`
methods. TCP and UDP policies and port registries are separate, while their
allocation and RSS machinery is shared. UDP close/drop discard queued datagrams
and release ports immediately; finish application-level exchanges first.
See [UDP client semantics and qualification](../docs/Design/App.md#fixed-peer-udp-clients).

For OS-thread access, create `DpdkBridge::pair()`, register workers with
`bridge_workers.spawn(&ctx.reactor)` and keep at least one callback running while
the bridge is in use. Worker tasks remain available until group shutdown; closed
worker channels are skipped. Bridge
handles are `Send + Sync`; local sockets are not. See
[bridge usage](src/bridge/mod.rs) and [DPDK build requirements](../dpdk-net-sys/README.md).
