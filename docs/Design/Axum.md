# Axum Integration Design

This document describes the design for integrating `dpdk-net` with [axum](https://github.com/tokio-rs/axum), the popular async web framework built on top of hyper and tokio.

The axum integration is built **on top of `DpdkApp`** (see [App.md](App.md)). `DpdkApp` handles EAL lcores, queues, reactors, and shutdown; the axum layer adds only HTTP serving.

## Implementation Status

✅ **Implemented** in `dpdk-net-tonic`, backed by [http-local](../../http-local/README.md):
- `serve()` function — accepts `TcpListener`, `Router`
- Delegates acceptance and HTTP task ownership to `http_local::axum::serve`
- Bridges axum's tower `Service` to hyper via `TowerToHyperService`
- Auto-detects HTTP/1.1 and HTTP/2 (cleartext h2c)
- Available via `dpdk_net_tonic::axum::serve`

The DPDK API now returns `Result<(), http_local::ServeError<ListenError>>`.
Shutdown stops acceptance and drains active connections, following the shared
server's axum-like defaults without an implicit drain deadline. Accept failures
are terminal rather than logged and retried indefinitely. This intentionally
replaces the earlier stop-accepting-only behavior.

For an explicit deadline, pass the listener directly to
`http_local::axum::serve` and configure `with_shutdown_timeout`. That operation
requires a timer-enabled Tokio runtime; the default `DpdkApp` runtime does not
enable Tokio timers.

🔲 **Not yet implemented:**
- `serve_with_config()` / `ServeConfig` (HTTP/2 tuning, max connections)

✅ **Tests:**
- `dpdk-net-test/tests/axum_client_test.rs` — axum server + `DpdkHttpClient` GET requests on same lcore
- `dpdk-net-test/tests/app_echo_test.rs` — raw TCP echo test for `DpdkApp`

---

## Design

**Key insight:** We bypass `axum::serve()` entirely because it requires `Send` streams. Instead we use hyper-util's `AutoBuilder` with a `LocalExecutor` (from `dpdk-net-util`) that spawns tasks via `tokio::task::spawn_local`.

| Constraint | dpdk-net | Standard axum |
|------------|----------|---------------|
| Thread model | `spawn_local` (single-threaded) | `spawn` (multi-threaded) |
| Socket type | `!Send` (uses `Rc<RefCell>`) | `Send` |
| Executor | `LocalExecutor` | `TokioExecutor` |
| Listener | Custom `TcpListener` | `TcpListener` from tokio |

### How It Works

1. `TcpListener` implements `futures_core::Stream` by polling its existing accept future.
2. The DPDK wrapper passes that stream, Router and shutdown signal to the shared server.
3. The shared server owns connection tasks, clones/wraps the Router and adapts futures-I/O for hyper.
4. The shared protocol builder handles HTTP/1.1 or HTTP/2, and connection logging lives in the shared layer.

**Key detail:** `serve_connection()` requires `I: Read + Write + Unpin + 'static` but does **not** require `Send` on `I`. Only `serve_connection_with_upgrades()` requires `Send`. This is why our `!Send` streams work.

See: [DPDK adapter](../../dpdk-net-tonic/src/axum/serve.rs) and
[shared server](../../http-local/src/server.rs).

---

## API

```rust
/// Serve an axum Router on a dpdk-net TcpListener.
/// Stops acceptance on shutdown, then drains active connections.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
) -> Result<(), http_local::ServeError<ListenError>>;
```

### Usage

```rust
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
```

---

## Limitations

1. **Cannot use `axum::serve()` directly** — requires `Send` bounds. Use `dpdk_net_tonic::axum::serve()` or `http_local::serve()` instead.
2. **Single-threaded per lcore** — connections are pinned to the lcore that received the SYN (via RSS hash).
3. **Shared state must be `Send + Sync`** — each lcore is a separate OS thread. Use `Arc<AtomicU64>`, not `Rc<Cell<_>>`.
4. **No WebSocket/HTTP upgrades** — hyper's upgrade I/O path requires `Send`.
5. **Some middleware may not compile** — if it requires `Send` on response bodies. Standard extractors (`Json`, `Query`, `Path`, `State`) work fine.

---

## Module Structure

```
dpdk-net-tonic/
├── src/
│   └── axum/
│       ├── mod.rs         # Re-exports serve
│       └── serve.rs       # serve()
```

No `tower` dependency needed — `hyper_util::service::TowerToHyperService` handles the bridging.

---

## Feature Comparison

| Feature | `axum::serve` | `dpdk_net_tonic::axum::serve` |
|---------|---------------|------------------------|
| Router support | ✅ | ✅ |
| Middleware | ✅ | ✅ |
| State extraction | ✅ | ✅ |
| HTTP/1.1 | ✅ | ✅ |
| HTTP/2 (h2c) | ✅ | ✅ |
| Graceful shutdown | ✅ (drains connections) | ✅ (shared tracked server) |
| Multi-threaded | ✅ | ❌ (single-threaded per lcore) |
| `Send` streams | Required | Not required |
| Cross-thread task spawn | ✅ | ❌ |

---

## References

- [DpdkApp Design](App.md)
- [HTTP Client Design](Client.md)
- [Implementation: serve.rs](../../dpdk-net-tonic/src/axum/serve.rs)
- [Test: axum_client_test.rs](../../dpdk-net-test/tests/axum_client_test.rs)
- [axum source - serve.rs](https://github.com/tokio-rs/axum/blob/main/axum/src/serve.rs)
- [hyper-util AutoBuilder](https://docs.rs/hyper-util/latest/hyper_util/server/conn/auto/struct.Builder.html)
- [hyper-util TowerToHyperService](https://docs.rs/hyper-util/latest/hyper_util/service/struct.TowerToHyperService.html)
- [Lower-level hyper integration](../../dpdk-net-test/src/app/http_server.rs)
