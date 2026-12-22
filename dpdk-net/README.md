# dpdk-net

Async TCP/UDP networking over DPDK and smoltcp, plus low-level DPDK wrappers.
TCP streams implement `futures_io::AsyncRead`/`AsyncWrite`. Sockets are `!Send`:
use them on the worker that owns their reactor.

## Requirements

Linux and an installed DPDK development environment; see
[build requirements](../dpdk-net-sys/README.md). Applications must initialize
EAL, configure a device and keep the reactor polling while sockets are in use.
[dpdk-net-util](../dpdk-net-util/README.md) provides an application runner.

## Experimental RX interrupts

`EthDevBuilder::rx_interrupts()` requests RX interrupt vectors. Before workers
start, `unsafe { RxInterrupt::register_port(&dev) }` creates a registration per
queue in queue ID order. The caller must own the started port exclusively and
keep it and EAL alive. Only the queue's worker should arm its registration.

On `ArmResult::Retry`, poll again. On `Armed`, recheck RX and software work
before waiting for readability on the registration's epoll fd. Bound the wait:
a PMD can discard a burst and return zero while more packets remain. Call `finish()`
even when skipping or cancelling the wait, and `close()` before device stop.
Do not read the PMD's fd directly. The [adaptive polling design](../docs/Design/AdaptivePolling.md)
describes the driver-specific behavior, including a [virtio startup failure
limitation](../docs/Design/AdaptivePolling.md#virtio-startup-failure-limitation)
that can leak eventfds on DPDK 25.11.3. Hardware qualification is pending.
For automatic idle waiting, use the [application polling modes](../dpdk-net-util/README.md#rx-polling-modes)
instead of manually registering queues. `Reactor::run` still busy polls.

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

### UDP Client

Associate one IPv4 peer without sending a packet or performing a handshake:

```rust,no_run
use dpdk_net::{runtime::ReactorHandle, socket::UdpSocket};
use smoltcp::wire::IpEndpoint;

async fn udp_echo(reactor: &ReactorHandle) -> Result<(), Box<dyn std::error::Error>> {
    let peer = IpEndpoint::new(smoltcp::wire::IpAddress::v4(10, 0, 0, 1), 9000);
    let socket = UdpSocket::connect(reactor, peer, 8, 8, 1472)?;
    socket.send(b"hello").await?;
    let mut response = [0; 1472];
    let length = socket.recv(&mut response).await?;
    assert_eq!(&response[..length], b"hello");
    socket.close();
    Ok(())
}
```

Single-queue clients need no RSS policy. Multi-queue clients require separate
`UdpPortRegistry` and `UdpRssPolicy` setup via `Reactor::with_udp_ports` and
`with_udp_rss`, or `DpdkApp::udp_client_rss()`. TCP policies cannot be substituted.
UDP close/drop release ports immediately; packet loss needs application handling.
See [UDP semantics and native qualification](../docs/Design/App.md#fixed-peer-udp-clients).
