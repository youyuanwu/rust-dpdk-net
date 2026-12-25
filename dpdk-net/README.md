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

`EthDevBuilder::rx_interrupts()` requests RX interrupt vectors for waiting modes.
Before launching workers, `unsafe { mode.register_port(&dev)? }` on
`dpdk_net::runtime::PollMode` returns one `RxRegistration` per queue in queue
ID order, or `None` for busy polling. Move each registration to the worker
that owns the matching queue. Keep the started port exclusively owned and
EAL alive until all workers have finished.

For separate packet and notification ports, use a
[`DeviceProfile`](src/runtime/device.rs) and call
`unsafe { profile.register_interrupts(mode)? }` instead. See the
[application example](../dpdk-net-util/README.md#rx-polling-modes).
`api::rte::eth::iter_ports()` enumerates ownerless ports.
`iter_all_ports()` also discovers ports owned by other PMDs. Neither
assumes contiguous IDs; discovering an owned port does not transfer ownership.

For a custom executor, implement [Runtime and FdNotifier](src/runtime/notifier.rs)
or use `dpdk_net_util::TokioRuntime`. The [core poller](src/runtime/polling.rs)
does not depend on Tokio. Use the same monotonic clock for interface setup,
`Runtime::now()` and `Runtime::sleep_until()`, including under virtual time.
On each worker, `NetworkPoller::new(runtime, reactor, registration)` takes
ownership of the reactor and its optional registration. If notifier registration
fails, the poller closes the RX source and reports any cleanup error as well.
For busy polling without a registration, use `NetworkPoller::busy(runtime, reactor)`
without specifying an RX source type. Use `handle()` to access sockets and
call `probe()` before starting work.

On each wake, call `resume(cx)` before checking cancellation, poll local tasks,
then call `poll_network(cx)`. `Ready` means yield and reschedule.
`Pending` means network wakes are registered; register cancellation before
parking. Call `close()` before stopping the port.

When using `RxInterrupt` directly instead, poll again on `ArmResult::Retry`.
On `Armed`, recheck RX and software work before parking. Bound the wait: a PMD
can discard a burst and return zero while more packets remain. Call `finish()`
even when skipping or cancelling the wait, and `close()` before device stop.
Do not read the PMD's fd directly. All PMDs use the same dispatch-then-disable
sequence. Only disable may return `-EAGAIN` to indicate an empty completion.
The [adaptive polling design](../docs/Design/AdaptivePolling.md) describes
the hardware assumptions, including a [virtio startup failure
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
`with_udp_rss`, or `DpdkApp::udp_client_rss(profile)`. Pass a caller-qualified
`RssProfile` to `UdpRssPolicy::query` or the app builder. TCP policies cannot be substituted.
UDP close/drop release ports immediately; packet loss needs application handling.
See [UDP semantics and native qualification](../docs/Design/App.md#fixed-peer-udp-clients).
