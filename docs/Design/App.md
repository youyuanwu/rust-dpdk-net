# DpdkApp Design

High-level application framework using DPDK's native lcore threading model. Each lcore gets its own RX/TX queue, smoltcp network stack, and tokio runtime.

Crate: `dpdk-net-util` ([`DpdkApp`](../../dpdk-net-util/src/app.rs), [`WorkerContext`](../../dpdk-net-util/src/context.rs))

Tests: [`app_echo_test.rs`](../../dpdk-net-test/tests/app_echo_test.rs), [`axum_client_test.rs`](../../dpdk-net-test/tests/axum_client_test.rs), [`tonic_grpc_test.rs`](../../dpdk-net-test/tests/tonic_grpc_test.rs), and all async tests in `dpdk-net-test/tests/`

## Architecture

Call `run()` on the main lcore that initialized EAL. The runner checks this
before device setup, and each worker verifies its assigned lcore before using
its queues. Each enabled lcore owns one RX/TX queue
pair. Only the prepared queue resources and shared configuration cross threads;
the runtime, reactor, application future and sockets are created on the owner.

| Layer | Responsibility |
| --- | --- |
| [Application runner](../../dpdk-net-util/src/app/runner.rs) | Own the device, prepare RSS and interrupts, launch workers and join them on the main lcore. |
| [Application device](../../dpdk-net-util/src/app/device.rs) | Configure the port and keep its mempool alive through stop and close, including on unwind. |
| [Network setup](../../dpdk-net-util/src/app/network.rs) | `NetworkSetup::prepare` validates steering and splits resources into one `SharedNetwork` and one `WorkerResources` per lcore. |
| [Coordination](../../dpdk-net-util/src/app/coordination.rs) | Synchronize workers, signal cancellation and collect errors without depending on a port or reactor. |
| [Worker runtime](../../dpdk-net-util/src/app/worker.rs) | Drive the `LocalSet` and reactor on one lcore, cancel tasks and drain sockets. |
| [Tokio adapter](../../dpdk-net-util/src/tokio.rs) | Implement the [worker-local runtime contracts](../../dpdk-net/src/runtime/notifier.rs) with `AsyncFd` and `Sleep`. |
| [Network polling](../../dpdk-net/src/runtime/polling.rs) | `NetworkPoller` owns the worker's reactor and optional interrupt wait, registers network wakes and acknowledges each arm. |
| [Network reactor](../../dpdk-net/src/runtime/reactor.rs) | Drive bounded smoltcp turns and expose readiness and deadlines without depending on Tokio. |
| [Socket ownership](../../dpdk-net/src/runtime/sockets.rs) | Retain TCP/UDP port leases and reclaim retired sockets. |

`AppRunner` prepares the per-lcore resources and `SharedState` before launch.
`SharedState` pairs the shared network with worker coordination. Each lcore
uses `SharedNetwork::create_reactor` to build its own reactor with its queue
endpoints. Workers rendezvous at three async barriers: after startup, after the last
application callback returns, and after socket and TX cleanup. Each barrier
is used once. A shared cancellation token releases waiters even if a worker
never launched. Every runtime polls local work before networking so a write
gets an egress turn before the worker can sleep.

## Usage

```rust
DpdkApp::new()
    .eth_dev(0)
    .ip(Ipv4Address::new(10, 0, 0, 10))
    .gateway(Ipv4Address::new(10, 0, 0, 1))
    .run(|ctx: WorkerContext| async move {
        let listener = TcpListener::bind(&ctx.reactor, 8080, 4096, 4096).unwrap();
        serve(listener, app, std::future::pending::<()>())
            .await
            .expect("HTTP server failed");
    });
```

### WorkerContext

| Field | Type | Description |
|-------|------|-------------|
| `lcore` | `Lcore` | The lcore this worker runs on |
| `queue_id` | `u16` | Queue ID (0 = main lcore, 1+ = workers) |
| `socket_id` | `u32` | NUMA socket ID |
| `reactor` | `ReactorHandle` | Create `TcpListener` or `TcpStream` |

## Shutdown

Each worker owns its `LocalSet` and socket cleanup guard. A callback returning leaves
its local tasks, sockets, and reactor active until all callbacks finish. Applications
must await work they want to complete gracefully before returning; detached tasks
do not delay group shutdown.

When all callbacks finish, the runner cancels remaining local tasks and closes
leftover sockets on every worker. Open TCP sockets are reset; already-closing TCP
sockets retain FIN/reset/TIME_WAIT cleanup. UDP sockets are closed and queued
datagrams discarded. Handles from the ended scope cannot open or use sockets.
Socket entries and their TCP leases remain owned until the handles are dropped.
Dropping TCP handles transfers cleanup to the reactor. After abandoned sockets
and buffered TX drain, any still-owned entries fail the group with an explicit
retained-socket error. Late drops safely remove their entries after reactor stop.

The reactor is polled independently of the application task scope. The last
callback starts group shutdown; the final barrier tracks socket and buffered-TX
cleanup. Every reactor keeps polling until all workers
finish cleanup, then the device is closed. There is no application or cleanup
timeout. Normal TCP timers still apply, and a peer that never completes an existing
FIN exchange can keep cleanup waiting.

The socket cleanup guard stays alive through the final barrier. An early worker can
still receive packets or buffer replies under TX backpressure while peers
drain. At exit it releases both packet batches, even if a reactor handle
escaped the application.

The DPDK axum/tonic serving wrappers now return `Result` and drain active
connections after their shutdown future completes. Accept failures are terminal
and returned to the worker instead of retried indefinitely.

Busy workers use the reactor's monotonic clock without a Tokio timer driver
by default. Call `DpdkApp::enable_time()` for application deadlines or pacing;
this does not enable RX interrupts. Waiting modes always enable Tokio timers.

Worker/reactor failure closes the group, cancels application scopes, and reclaims
abandoned sockets and queued packets with explicit failure reporting. Still-owned
socket entries remain until their handles are dropped. Rust panics are caught
before crossing the C lcore callback boundary. See [TCP active opens](TcpActiveOpen.md).
If worker launch fails, the runner cancels the group and joins only the lcores it
successfully launched; pre-existing work on a busy lcore is not joined.
On early worker exit, cancellation precedes Tokio runtime destruction so
blocking tasks can depend on peer cancellation. After joining workers the
application explicitly closes the device to report cleanup errors. If setup
fails after the port starts or the last callback reference panics on drop,
`AppDevice` stops and closes the port before releasing the mempool.

## Fixed-Peer UDP Clients

`DpdkApp::udp_client_rss(profile)` independently enables IPv4 UDP full-tuple RSS.
It can be combined with `tcp_active_open_rss(profile)`. Pass an explicit
`RssProfile::new(c"net_virtio")` to each for the qualified QEMU/virtio setup.
TCP and UDP policies share snapshot validation and Toeplitz/RETA lookup but are
different types; enabling TCP does not enable UDP client allocation.

Inside a worker, `UdpSocket::connect(&ctx.reactor, peer, rx_packets, tx_packets,
max_packet_size)` synchronously reserves an exclusive ephemeral UDP port whose
remote-to-local tuple maps to that worker, then binds the destination-selected
local address. No handshake or packet is sent by `connect`. `send`/`recv` use
the fixed peer; `send_to` rejects a different peer and `recv_from` filters foreign
IP/port tuples before checking truncation. Filtering is bounded and yields.

The runner shares separate TCP and UDP port registries. UDP binds exclude
connected client ports, but TCP may use the same numeric port. UDP close/drop
immediately discard queued datagrams and release reservations, without TCP's
TIME_WAIT retention. Existing unrestricted `bind`/`send_to` behavior remains
available; it does not gain outbound reply-placement guarantees.

Connected clients support unicast IPv4 and unfragmented datagrams up to 1472
bytes at a 1500-byte IP MTU. Device Ethernet frame capacity includes the separate
14-byte header so full-size IP packets do not get dropped as oversized.
UDP has no delivery acknowledgment, retry, or graceful flush. Applications must
finish their exchanges before closing and handle missing replies themselves;
the runner still imposes no timeout.

Native qualification on 2026-12-06 used DPDK 23.11.7, QEMU 8.2.2, in-process
virtio RSS, vhost off, and two queues. Both on-link and routed cases ran eight
simultaneous clients (four per worker), each exchanging 1,049,544 exact payload
bytes in 716 datagrams, including empty, odd-sized, and 1472-byte packets.
An independent verifier checked every actual RX queue against the read-back
40-byte key and full RETA. Changed-RSS rejection was verified after traffic on
both queues, before a new socket or datagram. This is not physical-NIC or
arbitrary-version qualification. See the [manual tools](../../tests/e2e/tcp-rss/README.md).

## Multi-Queue ARP

`DpdkApp` creates one `ArpFanout` endpoint per queue. One worker forwards
bounded copies of ARP replies; each worker retains its own smoltcp neighbor
cache and expiry rules. See [Internals](../Internals.md).

### Configurable ARP ingress queue

[Issue #68](https://github.com/youyuanwu/rust-dpdk-net/issues/68) records wire
ARP on queue 1 with Azure NetVSC/MANA. TCP RSS does not guarantee ARP placement.
The caller identifies the **one RX queue** expected to receive ARP replies.
This selects the software fan-out producer; it does not program NIC steering.

```rust
use dpdk_net_util::{ArpQueue, DpdkApp};

let app = DpdkApp::new().arp_queue(ArpQueue::Last);
```

The runner resolves the selection before opening the port, using the configured
RX queue count `N`, not lcore IDs or the NIC's maximum queue count. `First`
(default) means queue 0, `Last` means `N - 1`, and `Index(id)` selects a
specific queue. An index outside `0..N` fails startup. With one queue, all
valid selections resolve to zero and no inbox is allocated.

`ArpFanout::new(&queue_ids)` defaults to queue zero.
`ArpFanout::with_producer(&queue_ids, producer_id)` takes an RX queue ID
which must occur exactly once. Both preserve input order even for unsorted
queue IDs. With four queues and `Last`:

```text
Wire reply on Q3 -> original mbuf -> Q3 smoltcp
                 +-> SPSC inbox  -> Q0 smoltcp
                 +-> SPSC inbox  -> Q1 smoltcp
                 +-> SPSC inbox  -> Q2 smoltcp
```

There are `N - 1` [bounded SPSC inboxes](../../dpdk-net/src/device/inbox.rs).
Only the selected worker forwards valid Ethernet/IPv4 ARP replies in FIFO
order. Each recipient can buffer 64 inline 42-byte copies. Requests stay local;
inbox copies are never forwarded. The choice of producer does not change
per-destination drop reporting, [wakeups](AdaptivePolling.md) or
[worker lifetime](#shutdown).

On any other queue, wire ARP is processed locally without forwarding. The
`unexpected_queue` counter increments and rate-limited warnings report both
expected and actual queue IDs. The producer never switches at runtime.
Deployments that spread replies across queues remain unsupported.

`Last` is a candidate for the Azure benchmark caller, not a driver default.
Verify [reply placement on hardware](MultiQueueTesting.md#configurable-arp-tests)
before enabling multi-queue MANA. This setting does not change
[IPv4 fragment placement](IpFragmentation.md).

## Testing with Virtual Devices

| vdev | Use Case | External Tools? |
|------|----------|-----------------|
| `net_ring` + nodeaction | Integration tests (loopback) | No |
| `net_mock` | Ring-backed multiqueue, RSS and interrupt tests | No |
| `net_tap` | External/benchmark testing | Yes (`curl`, `wrk`) |

`net_ring` supports multiple queues but does not implement RSS hashing or RETA
configuration. The test crate's Rust `net_mock` PMD implements those callbacks
and RX interrupts. See [Multi-Queue and RSS Testing](MultiQueueTesting.md) for
the distinction between software tests and hardware qualification.

```bash
# net_ring loopback (two ports sharing a ring)
--vdev=net_ring0,nodeaction=CREATE --vdev=net_ring1,nodeaction=ATTACH

# net_tap (accessible from host)
--no-pci --vdev=net_tap0,iface=dtap0
# then: sudo ip addr add 10.0.0.1/24 dev dtap0 && sudo ip link set dtap0 up
```

## Limitations

1. EAL must be initialized first — user controls `-l` flag
2. Queue count == lcore count — no independent configuration
3. IP/gateway must be specified explicitly
4. Main lcore runs queue 0 and blocks until shutdown

## References

- [Axum Integration](Axum.md)
- [HTTP Client](Client.md)
- [Tonic gRPC](Tonic.md)
- [DPDK EAL Threading](https://doc.dpdk.org/guides/prog_guide/env_abstraction_layer.html#threading)
