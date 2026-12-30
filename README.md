# dpdk-net

[![CI](https://github.com/youyuanwu/rust-dpdk-net/actions/workflows/CI.yml/badge.svg)](https://github.com/youyuanwu/rust-dpdk-net/actions/workflows/CI.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

High-level async TCP/IP networking for Rust using [DPDK](https://github.com/DPDK/dpdk) for kernel-bypass packet I/O.

## What is this?

`dpdk-net` combines three technologies to provide high-performance networking:

- **[DPDK](https://github.com/DPDK/dpdk)** - Kernel-bypass packet I/O directly to/from the NIC
- **[smoltcp](https://github.com/smoltcp-rs/smoltcp)** - User-space TCP/IP stack
- **Async runtime** - Uses rust async runtime for task scheduling

This enables building network applications (HTTP servers, proxies, etc.) that bypass the kernel network stack entirely, achieving lower latency and higher throughput.

In the [net-bench](https://github.com/youyuanwu/net-bench) 64-byte echo test on Azure MANA,
`dpdk-adaptive` reached [8,762,291 echoes/s](https://github.com/youyuanwu/net-bench/blob/main/docs/bench/azure-mana-f2als-v7/current/peak-throughput.md#best-confirmed-loads),
**23.96x** the independently tuned kernel TCP peak.

## Architecture

```
┌─────────────────────────────────────────────────────────────────────┐
│                          Application Layer                          │
│  (axum, tonic gRPC, tonic-h3 gRPC/H3, hyper, TcpStream, UdpSocket)  │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                           Framework Layer                           │
│   http-local (local HTTP client/server, optional axum)              │
│   dpdk-net-util (DpdkApp, WorkerContext, DPDK HTTP adapters)        │
│   dpdk-net-tonic (DPDK axum serve, tonic serve/channel)             │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                         Async Runtime Layer                         │
│               RX polling: busy, interrupt or adaptive               │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                        TCP/IP Stack (smoltcp)                       │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                       DPDK (kernel-bypass I/O)                      │
└─────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
┌─────────────────────────────────────────────────────────────────────┐
│                             Hardware NIC                            │
└─────────────────────────────────────────────────────────────────────┘
```

## Features

- **Async/await support** - `TcpListener`, `TcpStream` with `futures_io::AsyncRead`/`AsyncWrite`; runtime-agnostic
- **axum integration** - Serve axum `Router` directly on DPDK sockets (`dpdk-net-tonic`)
- **tonic gRPC** - gRPC server and client over DPDK (`dpdk-net-tonic`)
- **QUIC ([Quinn](https://github.com/quinn-rs/quinn))** - Quinn endpoints over DPDK UDP sockets via [dpdk-net-quinn](dpdk-net-quinn/README.md)
- **gRPC over HTTP/3** - [tonic-h3](https://github.com/youyuanwu/tonic-h3) gRPC via QUIC/H3 over DPDK
- **HTTP client** - `DpdkHttpClient` for HTTP/1.1 and HTTP/2 requests (`dpdk-net-util`)
- **Multi-queue scaling** - RSS (Receive Side Scaling) distributes connections across CPU cores
- **DpdkApp framework** - Lcore-based application runner with per-queue smoltcp stacks
- **[RX polling modes](dpdk-net-util/README.md#rx-polling-modes)** - `DpdkApp` busy-polls by default.
  On Linux, `Interrupt` lets workers sleep after one idle turn; `Adaptive` waits
  for a configurable number of consecutive idle turns. Both are experimental
  and require an independent RX interrupt vector per queue.
- **CPU affinity** - Worker threads pinned to cores for optimal cache locality

## Crates

| Crate | Description |
|-------|-------------|
| `dpdk-net` | Core library: DPDK wrappers, smoltcp integration, async TCP sockets |
| `dpdk-net-sys` | FFI bindings to DPDK C library (generated via bindgen) |
| `http-local` | Transport-neutral local HTTP clients/servers and optional axum/tonic integration; no DPDK required |
| `dpdk-net-util` | `DpdkApp`, `WorkerContext`, DPDK HTTP client/pool, shared `LocalExecutor` re-export, OS-thread bridges |
| `dpdk-net-tonic` | DPDK axum serving, tonic gRPC serving/channels and native-transport bridges |
| `dpdk-net-quinn` | Quinn runtime and UDP socket adapter over the DPDK bridge |
| `dpdk-net-test` | Test harness, example servers, integration tests |

## Documentation
- [Local HTTP](http-local/README.md) - Transport-neutral `!Send` HTTP clients and servers
- [Architecture](docs/Architecture.md) - Crate structure and implementation details
- [Design](docs/Design/) - Design docs for DpdkApp, Axum, Tonic, HTTP Client
- [Benchmarks](docs/Bench/Benchmark.md) - Local ring tests and archived Azure HTTP results
- [Limitations](docs/Limitations.md) - Known limitations and constraints

## Requirements

These requirements apply to the DPDK backends. `http-local` builds without DPDK;
see its [README](http-local/README.md) for local HTTP usage.

- Linux with hugepages configured
- DPDK-compatible NIC (Intel, Mellanox, etc.) or virtual device for testing
- Root privileges (for DPDK memory and device access)

Run the dependency checker to see what is missing and how to install it:

```sh
./scripts/check-deps.sh            # build dependencies
./scripts/check-deps.sh --runtime  # also check hugepages and root access
./scripts/check-deps.sh --fix      # install missing packages via apt-get
```

## Getting Started

### Install DPDK

On Ubuntu 26.04 (or newer) the distro packages match the version this project
targets, so apt is the simplest option:

```sh
sudo apt-get install -y libdpdk-dev libjitterentropy3-dev
```

`libjitterentropy3-dev` is required because the build script reads DPDK's
static pkg-config metadata, which reaches `libcrypto.pc`.
`libcrypto.pc` references `libjitterentropy.a` without depending on the package
that ships it.

`dpdk-net-test` requires DPDK 25.11.3 to match its [vendored driver headers](dpdk-net-test/vendor/dpdk/README.md).
Check with `pkg-config --modversion libdpdk`. The production crates use the
public DPDK headers and do not require the driver SDK.

Alternatively, build DPDK from source:

```sh
cmake -S . -B build
cmake --build build --target dpdk_configure
cmake --build build --target dpdk_build --parallel
sudo cmake --build build --target dpdk_install
```

### Axum HTTP Server

```rust
use dpdk_net_util::{DpdkApp, WorkerContext};
use dpdk_net_tonic::axum::serve;
use dpdk_net::socket::TcpListener;
use axum::{Router, routing::get};
use smoltcp::wire::Ipv4Address;

fn main() {
    // Initialize EAL (e.g., via EalBuilder)
    // ...

    let app = Router::new().route("/", get(|| async { "Hello from DPDK!" }));

    DpdkApp::new()
        .eth_dev(0)
        .ip(Ipv4Address::new(10, 0, 0, 10))
        .gateway(Ipv4Address::new(10, 0, 0, 1))
        .run(move |ctx: WorkerContext| {
            let app = app.clone();
            async move {
                let listener = TcpListener::bind(&ctx.reactor, 8080, 4096, 4096).unwrap();
                serve(listener, app, std::future::pending::<()>())
                    .await
                    .expect("Axum server failed");
            }
        });
}
```

### Tonic gRPC Server

```rust
use dpdk_net_tonic::tonic::serve;
use dpdk_net::socket::TcpListener;

// Inside DpdkApp::run() closure:
let greeter = GreeterServer::new(MyGreeter::default());
let routes = tonic::service::Routes::new(greeter);
let listener = TcpListener::bind(&ctx.reactor, 50051, 4096, 4096).unwrap();
serve(listener, routes, std::future::pending::<()>())
    .await
    .expect("gRPC server failed");
```

## Project Status

⚠️ **APIs are unstable and subject to change.**

This project is under active development. The core functionality works, but the API surface is evolving.

## References
[References](./docs/References/OtherProjects.md)

## License

MIT
