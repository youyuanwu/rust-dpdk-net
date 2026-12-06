# dpdk-net

Async TCP/UDP networking over DPDK and smoltcp, plus low-level DPDK wrappers.
TCP streams implement `futures_io::AsyncRead`/`AsyncWrite`. Sockets are `!Send`:
use them on the worker that owns their reactor.

## Requirements

Linux and an installed DPDK development environment; see
[build requirements](../dpdk-net-sys/README.md). Applications must initialize
EAL, configure a device and keep the reactor polling while sockets are in use.
[dpdk-net-util](../dpdk-net-util/README.md) provides an application runner.

## Examples

### Server

Accept a connection inside a running DPDK worker. Keep its reactor polling
while the returned stream is in use.

```rust,no_run
use dpdk_net::runtime::ReactorHandle;
use dpdk_net::socket::{ListenError, TcpListener, TcpStream};

async fn accept(reactor: &ReactorHandle) -> Result<TcpStream, ListenError> {
    let mut listener = TcpListener::bind(reactor, 8080, 4096, 4096)?;
    listener.accept().await
}
```

### Client

Connect on a single-queue reactor and wait for the TCP handshake:

```rust,no_run
use dpdk_net::{runtime::ReactorHandle, socket::TcpStream};
use smoltcp::wire::IpAddress;

async fn connect(reactor: &ReactorHandle) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect(reactor, IpAddress::v4(10, 0, 0, 1), 8080, 0, 4096, 4096)?;
    stream.wait_connected().await.map_err(|()| std::io::Error::other("TCP connect failed"))?;
    Ok(stream)
}
```

For HTTP/gRPC, use [http-local](../http-local/README.md) or the
[DPDK adapters](../dpdk-net-tonic/README.md).
Multi-queue TCP listeners are supported. Active opens require shared TCP
ownership and an explicit, qualified RSS policy; unconfigured reactors return
`ConnectError::Unsupported`. See the [active-open design](../docs/Design/TcpActiveOpen.md).
