# dpdk-net-quinn

Quinn/QUIC over DPDK UDP sockets. `DpdkQuinnRuntime` uses
[DpdkBridge](../dpdk-net-util/README.md) for packet I/O and Tokio for timers and
task spawning; `DpdkQuinnSocket` implements Quinn's `AsyncUdpSocket`.

## Example

Create a bridge pair and register its workers on running DPDK lcores with
`bridge_workers.spawn(&ctx.reactor)`. On a separate, timer-enabled Tokio runtime,
pass `Some(tls)` for a server or `None` for a client to this helper.
The example also uses `dpdk-net-util` and `quinn`.

```rust,no_run
use dpdk_net_quinn::DpdkQuinnRuntime;
use dpdk_net_util::{BridgeError, DpdkBridge};

async fn endpoint(
    bridge: DpdkBridge,
    server: Option<quinn::ServerConfig>,
    port: u16,
) -> Result<quinn::Endpoint, BridgeError> {
    bridge.wait_ready().await;
    DpdkQuinnRuntime::new(bridge)
        .endpoint(quinn::EndpointConfig::default(), server, port)
        .await
}
```

Use the returned endpoint's normal Quinn accept/connect APIs. Clients create an
endpoint with `None` for the server configuration and set a client TLS config.
Use `DpdkQuinnRuntime::endpoint`, not Quinn's OS-socket constructors:
`wrap_udp_socket` is intentionally unsupported.

The bridge copies data across thread boundaries. Keep its lcores polling for
the lifetime of the endpoints. See [DPDK build requirements](../dpdk-net-sys/README.md)
and the [QUIC integration example](../dpdk-net-test/tests/quinn_bridge_test.rs).
