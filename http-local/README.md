# http-local

HTTP clients and servers for `!Send` transports, powered by Tokio local tasks.
Built on Hyper, with optional axum and tonic integration. "Local" means local-task
execution, not localhost-only networking. No DPDK, AF_XDP or smoltcp dependency.

## Features

| Feature | Provides |
|---------|----------|
| `http1` (default) | HTTP/1.1 clients and servers |
| `http2` | HTTP/2 and automatic HTTP/1.1/HTTP/2 cleartext serving; includes `http1` |
| `axum` | Router-specific serving; includes `http1` |
| `tonic` | Local gRPC channels and serving; includes `http2` and `axum`, not tonic's native transport |

Without protocol features, only `LocalExecutor` is exposed.

## Example

Enable `http-local`'s `axum` feature. This example uses Tokio TCP to demonstrate
the adapter; DPDK/XDP backends can supply their own incoming connection stream.
Also add `axum`, `futures-util`, `tokio` with `rt`, `macros` and `net`, and
`tokio-util` with `compat`.

```rust,no_run
use axum::{Router, routing::get};
use futures_util::stream;
use tokio::net::TcpListener;
use tokio_util::compat::TokioAsyncReadCompatExt;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tokio::task::LocalSet::new().run_until(async {
        let listener = TcpListener::bind("127.0.0.1:3000").await?;
        let incoming = stream::unfold(listener, |listener| async {
            let result = listener.accept().await.map(|(io, _)| io.compat());
            Some((result, listener))
        });
        let app = Router::new().route("/", get(|| async { "Hello from http-local!" }));
        http_local::axum::serve(incoming, app).await?;
        Ok(())
    }).await
}
```

## API and lifecycle

- Run operations in a Tokio `LocalSet` or local runtime. Connected I/O implements
  `futures_io::AsyncRead + AsyncWrite + Unpin + 'static`; I/O, bodies and service
  futures need not be `Send`. Hyper's errors must still be `Send + Sync`, and
  axum/tonic retain their own handler and state bounds.
- `Client::new(connector)` accepts an async `Uri`-to-I/O connector.
  `request` is one-shot; `connect` returns a persistent `Connection`.
  One-shot URIs must be absolute and omit user information. HTTP/1 supplies a
  missing `Host` and sends path/query on the wire.
- Already-connected I/O uses `Connection::http1` or `Connection::http2`.
  Drivers spawn automatically and log failures. Dropping client handles follows
  Hyper's lifetime semantics: retained HTTP/2 responses may keep transports alive.
  Consume or drop bodies; cleanup is asynchronous, with no `close`/`abort` API.
- `serve(incoming, service)` accepts connection results and a cloneable Tower
  service. Graceful shutdown/EOF stops acceptance and joins active connections;
  there is no default cap or drain deadline. An accept error or task panic
  cancels other connections; individual HTTP errors are logged and isolated.
- `.with_graceful_shutdown(signal)` enables shutdown.
  `.with_shutdown_timeout(duration)` bounds draining, cancels/joins remaining
  tasks and returns `ServeError::ShutdownTimeout`; it requires a timer-enabled
  Tokio runtime. Cancelling the server future aborts its owned tasks.
  `.http1_half_close(true)` opts into responses after peer write EOF.
- `tonic::Channel::new(http2_connection, endpoint)` supplies tonic request
  origins; `tonic::serve(incoming, routes)` shares the server lifecycle.
  Channels are local and not `Clone`. Endpoints require an `http`/`https` origin
  without user information; the backend must provide TLS for `https`.

Dialing, acceptance, reactors and DNS/TLS policy belong to the backend. No client
pooling, redirects, retries or HTTP upgrades/WebSockets are provided.
