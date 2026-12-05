# dpdk-net

Async TCP/UDP networking over DPDK and smoltcp, plus low-level DPDK wrappers.
TCP streams implement `futures_io::AsyncRead`/`AsyncWrite`. Sockets are `!Send`:
use them on the worker that owns their reactor.

## Requirements

Linux and an installed DPDK development environment; see
[build requirements](../dpdk-net-sys/README.md). Applications must initialize
EAL, configure a device and keep the reactor polling while sockets are in use.
[dpdk-net-util](../dpdk-net-util/README.md) provides an application runner.

## Example

Run this greeting server inside a `DpdkApp` worker. Add `futures-util` with its
`io` feature for the I/O extension methods.

```rust,no_run
use dpdk_net::{runtime::ReactorHandle, socket::TcpListener};
use futures_util::io::AsyncWriteExt;

async fn greet(reactor: &ReactorHandle) -> Result<(), Box<dyn std::error::Error>> {
    let mut listener = TcpListener::bind(reactor, 8080, 4096, 4096)?;
    loop {
        let mut stream = listener.accept().await?;
        stream.write_all(b"Hello from DPDK!\n").await?;
        stream.close().await?;
    }
}
```

For HTTP/gRPC, use [http-local](../http-local/README.md) or the
[DPDK adapters](../dpdk-net-tonic/README.md).
Multi-queue TCP listeners are supported; multi-queue active opens currently
return `ConnectError::Unsupported`. See [limitations](../docs/Limitations.md).
