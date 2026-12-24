# dpdk-net Architecture

This document describes the architecture of the `dpdk-net` crate, a Rust library that provides high-level async TCP/IP networking using [DPDK](https://www.dpdk.org/) for kernel-bypass packet I/O and [smoltcp](https://github.com/smoltcp-rs/smoltcp) for the TCP/IP stack.

## Overview

```
┌─────────────────────────────────────────────────────────────────────┐
│                        Application Layer                            │
│   (axum, tonic gRPC, hyper, TcpStream, TcpListener)                 │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                    Framework Layer                                  │
│   dpdk-net-util (DpdkApp, WorkerContext, HTTP client,               │
│                  axum serve, tonic serve/channel)                    │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                    Async Runtime Layer                               │
│   ┌─────────────────────────────────────────────────────────────┐   │
│   │  Reactor  │  TcpStream (futures_io AsyncRead/AsyncWrite)    │   │
│   └─────────────────────────────────────────────────────────────┘   │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                      TCP/IP Stack (smoltcp)                         │
│       Interface │ SocketSet │ NeighborCache │ Routes                │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                    DPDK Device Adapter Layer                        │
│         DpdkDevice (implements smoltcp::phy::Device)        │
│                   ArpFanout (multi-queue replies)                    │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                     DPDK RTE API Wrappers                           │
│   EAL │ EthDev │ MemPool │ Mbuf │ RxQueue/TxQueue │ RSS             │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│               dpdk-net-sys (FFI Bindings via bindgen)               │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                           DPDK C Library                            │
│                    (libdpdk, mlx5 PMD, etc.)                        │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                         Hardware NIC                                │
│                (Azure accelerated networking, etc.)                 │
└─────────────────────────────────────────────────────────────────────┘
```

## Crate Structure

The project is organized into four crates:

### 1. `dpdk-net-sys` - FFI Bindings

Low-level Rust bindings to DPDK C library, generated via `bindgen`.

- **[build.rs](../dpdk-net-sys/build.rs)** - Generates bindings using `pkg-config` for DPDK discovery
- **[wrapper.h](../dpdk-net-sys/include/wrapper.h)** - C header with inline wrapper functions
- **[wrapper.c](../dpdk-net-sys/src/wrapper.c)** - C helper functions for complex macros

Key bindings include:
- `rte_eal_init` / `rte_eal_cleanup` - EAL lifecycle
- `rte_pktmbuf_*` - Packet buffer operations
- `rte_eth_*` - Ethernet device configuration
- RSS constants (`RUST_RTE_ETH_RSS_*`) for multi-queue distribution

### 2. `dpdk-net` - Core Library

The main library providing safe Rust abstractions over DPDK and smoltcp integration.

#### Module: `api::rte` - DPDK Runtime Environment Wrappers

| File | Purpose |
|------|---------|
| [eal.rs](../dpdk-net/src/api/rte/eal.rs) | EAL initialization builder (`EalBuilder`) with options like `--vdev`, `--no-huge`, `--allow` |
| [eth.rs](../dpdk-net/src/api/rte/eth.rs) | Ethernet device configuration (`EthDevBuilder`, `EthConf`), RSS setup, queue configuration |
| [interrupt.rs](../dpdk-net/src/api/rte/interrupt.rs) | `RxSource` and `RxInterrupt` - Queue notification contract and native interrupt registration |
| [pktmbuf.rs](../dpdk-net/src/api/rte/pktmbuf.rs) | Memory pool management (`MemPool`, `MemPoolConfig`) |
| [mbuf.rs](../dpdk-net/src/api/rte/mbuf.rs) | Packet buffer wrapper (`Mbuf`) with RAII and safe data access |
| [queue.rs](../dpdk-net/src/api/rte/queue.rs) | RX/TX queue handles (`RxQueue`, `TxQueue`) with burst operations |
| [thread.rs](../dpdk-net/src/api/rte/thread.rs) | Thread registration (`ThreadRegistration`) and CPU affinity (`set_cpu_affinity`) |

#### Module: `tcp` - TCP Stack Integration

| File | Purpose |
|------|---------|
| [dpdk_device.rs](../dpdk-net/src/tcp/dpdk_device.rs) | `DpdkDevice` - smoltcp `Device` trait implementation |
| [arp.rs](../dpdk-net/src/device/arp.rs) | `ArpFanout` - Bounded actual-reply distribution from queue zero |
| [reactor.rs](../dpdk-net/src/runtime/reactor.rs) | `Reactor` - Bounded network processing, readiness and deadlines |
| [polling.rs](../dpdk-net/src/runtime/polling.rs) | `NetworkPoller` - Own one reactor and coordinate RX arm/recheck and wake deadlines |
| [notifier.rs](../dpdk-net/src/runtime/notifier.rs) | `Runtime` and `FdNotifier` - Worker-local timer and descriptor readiness contracts |
| [sockets.rs](../dpdk-net/src/runtime/sockets.rs) | `ReactorHandle` - Socket ownership and cleanup |
| [async_net/socket.rs](../dpdk-net/src/tcp/async_net/socket.rs) | `TcpStream`, `TcpListener` - Async TCP sockets with `futures_io::AsyncRead`/`AsyncWrite` |

### 3. `dpdk-net-util` - Application Framework & HTTP Client

Shared utilities: `DpdkApp` (lcore-based application runner), `WorkerContext`, HTTP client, OS thread TCP bridge, and `LocalExecutor`.

| File | Purpose |
|------|---------|---|
| [app.rs](../dpdk-net-util/src/app.rs) | `DpdkApp` - Builder and application entry point |
| [runner.rs](../dpdk-net-util/src/app/runner.rs) | `AppRunner` - Own the [device and pool](../dpdk-net-util/src/app/device.rs), launch and join lcores |
| [network.rs](../dpdk-net-util/src/app/network.rs) | Shared network configuration, port registries and per-queue endpoints |
| [coordination.rs](../dpdk-net-util/src/app/coordination.rs) | Worker barriers, cancellation and failure reporting |
| [worker.rs](../dpdk-net-util/src/app/worker.rs) | Per-lcore Tokio runtime, local tasks, cancellation and socket cleanup |
| [tokio.rs](../dpdk-net-util/src/tokio.rs) | `TokioRuntime` and `TokioFdNotifier` - Tokio timer and descriptor readiness adapters |
| [context.rs](../dpdk-net-util/src/context.rs) | `WorkerContext` - Per-lcore context (reactor, queue_id, etc.) |
| [client.rs](../dpdk-net-util/src/client.rs) | `DpdkHttpClient` - High-level HTTP client |
| [connection.rs](../dpdk-net-util/src/connection.rs) | `Connection` - Persistent HTTP/1.1 or HTTP/2 connection |
| [pool.rs](../dpdk-net-util/src/pool.rs) | `ConnectionPool` - Per-host connection reuse |
| [executor.rs](../dpdk-net-util/src/executor.rs) | `LocalExecutor` - `!Send` executor for hyper |
| [bridge/](../dpdk-net-util/src/bridge/) | OS thread TCP bridge — `DpdkBridge`, `BridgeTcpStream`, `BridgeTcpListener` |
| [axum/](../dpdk-net-util/src/axum/) | `serve()` — Axum Router on dpdk-net (feature: `axum`) |
| [tonic/](../dpdk-net-util/src/tonic/) | `serve()` + `DpdkGrpcChannel` — gRPC support (feature: `tonic`) |

Design: [App.md](Design/App.md), [Client.md](Design/Client.md), [OsThreadBridge.md](Design/OsThreadBridge.md), [Axum.md](Design/Axum.md), [Tonic.md](Design/Tonic.md)

### 4. `dpdk-net-test` - Test Harness & Examples

Testing infrastructure and example servers.

| File | Purpose |
|------|---------|
| [dpdk_test.rs](../dpdk-net-test/src/dpdk_test.rs) | `DpdkTestContext` / `create_test_context()` - Test harness for virtual devices |
| [app/echo_server.rs](../dpdk-net-test/src/app/echo_server.rs) | TCP echo server implementation |
| [app/http_server.rs](../dpdk-net-test/src/app/http_server.rs) | HTTP/1.1 and HTTP/2 servers using hyper |
| [app/tokio_server.rs](../dpdk-net-test/src/app/tokio_server.rs) | Standard tokio HTTP servers for benchmarking comparison |

---

## Core Components

### DpdkDevice

The bridge between DPDK and smoltcp. Implements `smoltcp::phy::Device` to provide packet I/O.

```rust
pub struct DpdkDevice {
    rxq: RxQueue,              // DPDK receive queue
    txq: TxQueue,              // DPDK transmit queue
    mempool: Arc<MemPool>,     // Shared packet buffer pool
    rx_batch: ArrayVec<Mbuf, 64>,  // Buffered received packets
    tx_batch: ArrayVec<Mbuf, 64>,  // Buffered packets to transmit
    arp_fanout: Option<ArpFanout>,  // Bounded multi-queue reply transport
    // ...
}
```

**Key operations:**
- `receive()` - Returns `(RxToken, TxToken)` pair for smoltcp to consume
- `transmit()` - Allocates mbuf for smoltcp to fill with outgoing packet
- `inject_rx_packet()` - Injects fake packets (used for ARP pre-population)

**RX/TX Batching Strategy:**
- **RX**: Drain-then-refill pattern. Only polls hardware when `rx_batch` is empty.
  This minimizes DPDK API calls and improves cache locality.
- **TX**: Non-blocking flush. Attempts to send once per poll cycle without spinning.
  If the hardware TX ring is full, packets remain in `tx_batch` for the next cycle.
  Local RX delivery pauses when the software TX batch is also full. Explicit
  fragment ingress can still process buffered fragments, but retained ordinary
  packets prevent RX refilling until local delivery resumes.

### Reactor

The reactor is runtime-agnostic. Standalone reactors and `DpdkApp` workers share
one bounded turn: process up to the ingress batch limit, always run egress,
flush TX, then reclaim abandoned sockets whose TCP tuples have been released.
`ReactorHandle::group_closed()` reports closure of either protocol's port registry.
The standalone loop yields after each turn:

```rust
impl Reactor<DpdkDevice> {
    pub async fn run_with_batch_size(self, batch_size: usize, cancel: Rc<Cell<bool>>) {
        let handle = self.handle();
        while !cancel.get() && !handle.group_closed() {
            let now = Instant::from(std::time::Instant::now());
            self.inner.borrow_mut().poll_turn(now, batch_size);
            yield_now().await;
        }
    }
}
```

**Why continuous polling?** The default reactor polls DPDK RX queues continuously
to avoid wakeup latency. `DpdkApp` can instead use [interrupt-assisted polling](Design/AdaptivePolling.md)
to wait for RX, application work or protocol deadlines when idle.

### TcpStream / TcpListener

Async TCP sockets using smoltcp's TCP implementation.

```rust
// Connect to a remote host
let stream = TcpStream::connect(&handle, remote_addr, remote_port, local_port, 4096, 4096)?;
stream.wait_connected().await?;

// Send/receive data
stream.send(&data).await?;
let n = stream.recv(&mut buf).await?;
```

Nagle's algorithm is enabled by default on connected and accepted streams.
Use `stream.set_nodelay(true)?` for latency-sensitive small writes, or
`stream.set_nodelay(false)?` to restore the default.

**Waker Integration:** When a socket operation would block, smoltcp registers the waker:
```rust
// In TcpStream::poll_recv()
socket.register_recv_waker(cx.waker());  // smoltcp will wake us when data arrives
```

### futures_io Integration

`TcpStream` directly implements `futures_io::AsyncRead` and `futures_io::AsyncWrite`, enabling use with:
- `hyper` for HTTP servers (via `tokio_util::compat` adapter)
- `tokio-util` codecs
- Any async I/O framework that uses `futures_io` traits

```rust
use tokio_util::compat::FuturesAsyncReadCompatExt;

let io = TokioIo::new(stream.compat());  // For hyper
let (sender, conn) = http1::handshake(io).await?;
```

---

## Polling Strategy & DoS Avoidance

The reactor's polling loop is carefully designed to balance throughput, latency, and fairness.

### Batch Processing

Packets are processed in configurable batches (default: 32) before yielding:

```
┌─────────────────────────────────────────────────────────────────┐
│                      Reactor Loop Iteration                     │
├─────────────────────────────────────────────────────────────────┤
│  1. poll_ingress_single() × N    (up to batch_size packets)     │
│  2. poll_egress()                (send ACKs, responses)         │
│  3. cleanup_orphaned()           (remove closed sockets)        │
│  4. yield_now()                  (let application tasks run)    │
└─────────────────────────────────────────────────────────────────┘
```

### DoS Prevention: Ingress/Egress Balance

**Problem:** Under a packet flood, if we only process ingress, we would:
- Fill up socket receive buffers
- Never send ACKs (egress starved)
- Cause TCP connections to break

**Solution:** Break from ingress loop after `batch_size` packets to run egress:

```rust
if packets_processed >= batch_size {
    // Hit batch limit - break to run egress before yielding
    // This prevents DoS: we must send ACKs/responses, not just receive
    break;
}
```

This ensures that even during a flood:
1. We receive up to 32 packets
2. We send all queued ACKs/responses (egress)
3. We yield to application handlers
4. Repeat

### Yield Strategy

The reactor **always yields** after each loop iteration:

| Scenario | Behavior |
|----------|----------|
| No packets (idle) | ingress returns None → egress → yield |
| Light traffic (1-31) | ingress processes all → egress → yield |
| Heavy traffic (32+) | ingress hits batch limit → egress → yield |

**Why always yield?** The reactor runs in a tokio `LocalSet` alongside application tasks (accept handlers, recv/send futures). Without yielding, those tasks would never be polled:

```
┌─────────────────────────────────────────────────────────────────┐
│                    tokio LocalSet                               │
│  ┌──────────────┐  ┌──────────────┐  ┌──────────────┐           │
│  │   Reactor    │  │   Accept     │  │   HTTP       │           │
│  │  (polling)   │  │   Handler    │  │   Handler    │           │
│  └──────────────┘  └──────────────┘  └──────────────┘           │
│         │                 ▲                 ▲                   │
│         └─── yield_now() ─┴─────────────────┘                   │
│              (gives other tasks a chance to run)                │
└─────────────────────────────────────────────────────────────────┘
```

### Configurable Batch Size

The batch size controls the tradeoff between throughput and responsiveness:

| Batch Size | Throughput | Latency | Use Case |
|------------|------------|---------|----------|
| 1-8        | Lower      | Best    | Latency-critical applications |
| 16-32      | Balanced   | Good    | Mixed workloads (default) |
| 64-128     | Higher     | Worse   | High-throughput bulk transfers |

```rust
// Custom batch size
reactor.run_with_batch_size(64, cancel).await;
```

---

## Multi-Queue Architecture

For high-throughput scenarios, the library supports multiple hardware queues with RSS (Receive Side Scaling).

### RSS Distribution

```
                     ┌─────────────────┐
   Incoming Packets  │   Hardware NIC  │
   ─────────────────►│  RSS Hash Unit  │
                     └────────┬────────┘
                              │ Hash on 4-tuple
                              │ (src_ip, dst_ip, src_port, dst_port)
           ┌──────────────────┼──────────────────┐
           ▼                  ▼                  ▼
    ┌──────────────┐   ┌──────────────┐   ┌──────────────┐
    │   Queue 0    │   │   Queue 1    │   │   Queue N    │
    │  (Thread 0)  │   │  (Thread 1)  │   │  (Thread N)  │
    │              │   │              │   │              │
    │  smoltcp     │   │  smoltcp     │   │  smoltcp     │
    │  Interface   │   │  Interface   │   │  Interface   │
    └──────────────┘   └──────────────┘   └──────────────┘
```

**Configuration in code:**
```rust
use dpdk_net::api::rte::eth::rss_hf;

let eth_conf = EthConf::new()
    .rss_with_hash(rss_hf::NONFRAG_IPV4_TCP | rss_hf::NONFRAG_IPV6_TCP);
```

### CPU Affinity (Thread Pinning)

Each worker thread is pinned to a specific CPU core for optimal performance:

```rust
// DpdkApp uses EAL lcores which are automatically pinned to CPUs
// Each lcore thread has CPU affinity set by DPDK's EAL initialization
```

**Why CPU affinity matters:**

| Without Affinity | With Affinity |
|------------------|---------------|
| Thread migrates between CPUs | Thread stays on one CPU |
| L1/L2/L3 cache constantly invalidated | Caches stay warm |
| Cross-NUMA memory access possible | NUMA-local access |
| ~10-30% performance loss | Optimal performance |

`DpdkApp` uses native EAL lcores, where each lcore thread is pinned via `pthread_setaffinity_np()`.

```
┌─────────────────────────────────────────────────────────────────┐
│                         NUMA Node 0                             │
│  ┌─────────┐  ┌─────────┐  ┌─────────┐  ┌─────────┐             │
│  │  CPU 0  │  │  CPU 1  │  │  CPU 2  │  │  CPU 3  │             │
│  │ Queue 0 │  │ Queue 1 │  │ Queue 2 │  │ Queue 3 │             │
│  │ Thread  │  │ Thread  │  │ Thread  │  │ Thread  │             │
│  └─────────┘  └─────────┘  └─────────┘  └─────────┘             │
│                      │                                          │
│                      ▼                                          │
│              ┌──────────────┐                                   │
│              │   NIC + DMA  │                                   │
│              │   (Queue 0-3)│                                   │
│              └──────────────┘                                   │
└─────────────────────────────────────────────────────────────────┘
```

### Cross-Queue ARP Discovery

**Problem:** Each queue has an independent smoltcp interface with its own ARP cache. ARP replies (not matched by TCP RSS) typically all go to queue 0. Other queues never learn the gateway MAC.

**Solution:** `ArpFanout` provides one bounded SPSC inbox per worker other than
the [configured producer](Design/App.md#configurable-arp-ingress-queue) (default:
queue zero). The producer copies Ethernet/IPv4 ARP replies into those inboxes and still
delivers the original packet locally. Each recipient uses ordinary smoltcp
validation and neighbor expiry; there is no persistent shared mapping database.

Copies are inline 42-byte frames, with at most 64 pending per recipient. Full
inboxes drop only the newest destination copy, increment an overflow counter,
and emit rate-limited warnings. Other queues keep running; later normal ARP
discovery can recover. Copied and network ingress alternate when both are ready.
See [Internals](Internals.md) for placement, lifetime, and overload contracts.

---

## Memory Management

### Mbuf Lifecycle

```
┌──────────────────┐
│     MemPool      │  Hugepage-backed pool of packet buffers
└────────┬─────────┘
         │ alloc
         ▼
┌──────────────────┐
│      Mbuf        │  Single packet buffer (2KB + headroom)
│  ┌────────────┐  │
│  │  headroom  │  │  128 bytes reserved at front
│  ├────────────┤  │
│  │   data     │  │  Packet data (up to MTU + headers)
│  ├────────────┤  │
│  │  tailroom  │  │  Unused space at end
│  └────────────┘  │
└────────┬─────────┘
         │
    ┌────┴────┐
    ▼         ▼
 transmit   drop
 (DPDK      (returned
  frees)     to pool)
```

**Key invariants:**
- `Mbuf` is `Send` but not `Sync` (single-threaded access)
- Transmitted mbufs are owned by DPDK (use `mem::forget`)
- Dropped mbufs are returned to the pool via DPDK free

### Zero-Copy Path

```rust
impl phy::RxToken for DpdkRxToken {
    fn consume<R, F>(self, f: F) -> R
    where F: FnOnce(&[u8]) -> R
    {
        f(self.mbuf.data())  // Direct pointer into DMA buffer
    }
}
```

Smoltcp reads directly from the DPDK mbuf - no copy needed for receive path.

---

## Test Infrastructure

### create_test_context()

For manual (non-async) tests using virtual devices (no hardware required):

```rust
let (ctx, device) = create_test_context()?;
```

Creates a `net_ring0` virtual loopback device with default settings.
For async tests, use `DpdkApp` from `dpdk-net-util` instead.

### Test Files

Async tests use `DpdkApp` + `WorkerContext`. Manual tests use `create_test_context()` with raw smoltcp.

| Test | Pattern | Description |
|------|---------|-------------|
| [app_echo_test.rs](../dpdk-net-test/tests/app_echo_test.rs) | DpdkApp | Raw TCP echo via `DpdkApp` |
| [axum_client_test.rs](../dpdk-net-test/tests/axum_client_test.rs) | DpdkApp | Axum server + `DpdkHttpClient` |
| [tonic_grpc_test.rs](../dpdk-net-test/tests/tonic_grpc_test.rs) | DpdkApp | gRPC server + `DpdkGrpcChannel` client |
| [tcp_echo_async_test.rs](../dpdk-net-test/tests/tcp_echo_async_test.rs) | DpdkApp | Async TCP echo with `EchoServer` |
| [http_echo_test.rs](../dpdk-net-test/tests/http_echo_test.rs) | DpdkApp | HTTP/1.1 with hyper |
| [http2_echo_test.rs](../dpdk-net-test/tests/http2_echo_test.rs) | DpdkApp | HTTP/2 (h2c) with hyper |
| [http_auto_echo_test.rs](../dpdk-net-test/tests/http_auto_echo_test.rs) | DpdkApp | Auto-detect HTTP version |
| [manual_tcp_echo_test.rs](../dpdk-net-test/tests/manual_tcp_echo_test.rs) | create_test_context | Manual smoltcp polling (loopback) |
| [manual_tcp_echo_stress_test.rs](../dpdk-net-test/tests/manual_tcp_echo_stress_test.rs) | create_test_context | Manual stress test (sequential clients) |
| [udp_echo_test.rs](../dpdk-net-test/tests/udp_echo_test.rs) | Raw EAL | UDP echo test |

---

## Typical Request Flow

```
1. Application calls stream.recv(&mut buf).await
         │
         ▼
2. TcpStream::poll_recv() called by executor
         │
         ▼
3. Check smoltcp socket buffer for data
         │
    ┌────┴────┐
    ▼         ▼
 Data?     No data
    │         │
    │         ▼
    │    Register waker with smoltcp
    │    Return Poll::Pending
    │
    ▼
4. Return data, Poll::Ready(Ok(n))

═══════════════════════════════════════════

Meanwhile, Reactor::run() loop:

1. DPDK RxQueue::rx() polls hardware
         │
         ▼
2. DpdkDevice buffers mbufs
         │
         ▼
3. smoltcp Interface::poll_ingress_single()
   - Parses Ethernet/IP/TCP headers
   - Updates socket state
   - Copies payload to socket buffer
   - Wakes registered wakers ◄─────── This wakes our recv future!
         │
         ▼
4. smoltcp Interface::poll_egress()
   - Generates outgoing packets (ACKs, data)
         │
         ▼
5. TxQueue::tx() sends to hardware
```

---

## Configuration Constants

| Constant | Default | Purpose |
|----------|---------|---------|
| `DEFAULT_MTU` | 1500 | Maximum payload size |
| `DEFAULT_MBUF_HEADROOM` | 128 | Reserved space at front of mbuf |
| `DEFAULT_MBUF_DATA_ROOM_SIZE` | 2176 | Total mbuf data capacity |
| `DEFAULT_NUM_MBUFS` | 8191 | Mempool size (2^n - 1 optimal) |
| `DEFAULT_NB_DESC` | 1024 | Ring buffer descriptors per queue |
| `DEFAULT_INGRESS_BATCH_SIZE` | 32 | Packets processed before yield |

---

## Dependencies

| Crate | Purpose |
|-------|---------|
| `smoltcp` | User-space TCP/IP stack |
| `tokio` | Async runtime |
| `hyper` / `hyper-util` | HTTP client/server |
| `axum` | Web framework (dpdk-net-util, feature: `axum`) |
| `tonic` / `prost` | gRPC framework + protobuf (dpdk-net-util, feature: `tonic`) |
| `arrayvec` | Fixed-size stack-allocated vectors |
| `arc-swap` | Lock-free atomic Arc operations |
| `nix` | Unix system calls |
| `tracing` | Structured logging |

---

## Future Improvements

1. **UDP support** - Currently focused on TCP; UDP sockets partially implemented
2. **IPv6** - smoltcp supports it; needs testing with RSS
3. **Connection migration** - Handle packets arriving on wrong queue
4. **Hardware offloads** - TCP checksum offload, TSO/LRO
5. **Metrics** - Prometheus integration for queue stats
