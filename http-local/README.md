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

## Examples

### Client

With the default `http1` feature, pass connected futures-I/O from your backend
while a Tokio runtime is running. The example also uses `bytes`, `futures-io`,
`http-body-util`, `hyper` and `tokio` with its `rt` feature.

```rust,no_run
use bytes::Bytes;
use futures_io::{AsyncRead, AsyncWrite};
use http_body_util::Empty;
use http_local::{BoxError, Connection};
use hyper::Request;

async fn get(io: impl AsyncRead + AsyncWrite + Unpin + 'static) -> Result<(), BoxError> {
    tokio::task::LocalSet::new().run_until(async move {
        let mut connection = Connection::http1(io).await?;
        let request = Request::get("/")
            .header("Host", "example.test")
            .body(Empty::<Bytes>::new())?;
        let response = connection.send_request(request).await?;
        println!("Status: {}", response.status());
        Ok(())
    }).await
}
```

### Server (`axum` feature)

Pass your backend's incoming connection stream while a Tokio runtime is running.
The example also uses `axum`, `futures-core`, `futures-io` and `tokio`.

```rust,no_run
use axum::{Router, routing::get};
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};
use http_local::ServeError;

async fn serve<T, E>(incoming: impl Stream<Item = Result<T, E>>) -> Result<(), ServeError<E>>
where
    T: AsyncRead + AsyncWrite + Unpin + 'static,
    E: 'static,
{
    let app = Router::new().route("/", get(|| async { "Hello from http-local!" }));
    tokio::task::LocalSet::new().run_until(async {
        http_local::axum::serve(incoming, app).await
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
