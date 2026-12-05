# http-local

HTTP clients and servers for `!Send` transports, powered by Tokio local tasks.
Built on hyper, with optional axum and tonic integration. "Local" means local-task
execution, not localhost-only networking.

This crate does not depend on DPDK, AF_XDP, smoltcp or a native packet-I/O library.
Transport backends own dialing, acceptance, addresses, source ports and reactors.
Connected I/O implements `futures_io::AsyncRead + AsyncWrite + Unpin + 'static`.

## Features

| Feature | Behavior |
|---------|----------|
| `http1` (default) | HTTP/1.1 clients and servers |
| `http2` | Adds HTTP/2 clients and automatic HTTP/1.1/HTTP/2 cleartext serving; includes `http1` |
| `axum` | Adds `http_local::axum::serve` for an axum `Router`; includes `http1` |
| `tonic` | Adds local tonic channels and serving; includes `http2` and `axum`, not tonic's native transport |

Without protocol features, only `LocalExecutor` is exposed. Axum's own
handler/state/middleware bounds are unchanged.

## Local execution

Run HTTP operations inside a Tokio `LocalSet` (or local runtime):

```rust
let local = tokio::task::LocalSet::new();
local.run_until(async {
    // Run your backend reactor and HTTP operations here.
}).await;
```

The crate does not create a runtime or start a backend reactor. I/O, connectors,
services, request bodies and their futures do not need to implement `Send`.
Hyper still requires body and service errors to convert to
`Box<dyn std::error::Error + Send + Sync>`.
Configured shutdown deadlines require the enclosing Tokio runtime's timer
driver to be enabled; a `LocalSet` does not enable that driver itself.

## Client

Supply a connector that maps an owned `hyper::Uri` to connected futures-I/O.
Connectors may capture worker-local reactor handles:

```rust,ignore
let client = http_local::Client::new(connector);
let response = client.request(
    hyper::Request::get("http://service.test/health")
        .body(http_body_util::Empty::<bytes::Bytes>::new())?
).await?;
```

One-shot requests require an absolute URI without user information.
HTTP/1.1 requests receive a `Host`
header when absent and use the URI's path/query on the wire. The connector is
responsible for scheme handling, including supplying TLS when appropriate.

For keep-alive, use `client.connect(uri).await?` and repeatedly call
`connection.send_request(request)`. With the `http2` feature, select
`client.http_version(http_local::HttpVersion::Http2)`; owned response futures
allow multiple outstanding requests on one connection.

For already-connected I/O, use `Connection::http1(io)` or `Connection::http2(io)`.
Drivers are spawned automatically and failures are logged. Client handles and
response bodies follow Hyper's lifetime semantics: dropping a connection handle
does not explicitly abort its driver, and HTTP/2 response streams can keep the
transport alive. Consume or drop response bodies when they are no longer needed.
Cleanup is asynchronous; the client provides no explicit `close()`/`abort()` API
or cancel-and-join guarantee for Hyper's background tasks.

The initial client does not provide pooling, redirects, retries or DNS/TLS policy.

## Server

The high-level server accepts `Stream<Item = Result<Io, AcceptError>>` and a
cloneable Tower service. It pins incoming streams internally, so they need not
be `Unpin`. An axum `Router` can be passed directly to `http_local::serve`:

```rust,ignore
http_local::serve(incoming, router)
    .with_graceful_shutdown(shutdown)
    .await?;
```

With the optional `axum` feature, `http_local::axum::serve` is a Router-specific
entry point with the same lifecycle.

- Like upstream axum, there is no default connection cap or forced drain deadline.
- Graceful shutdown or incoming EOF drops the incoming stream, stops acceptance,
  tells active HTTP connections to shut down gracefully, and joins their tasks.
- `.with_shutdown_timeout(duration)` opts into a bounded drain. On expiry,
  remaining tasks are cancelled and joined; `ServeError::ShutdownTimeout`
  reports their count.
- Cancelling the running server future aborts its owned connection tasks.
- An incoming `Err` is terminal: existing connections are cancelled and joined
  before `ServeError::Accept` is returned. Unlike axum's infallible listener,
  this stream makes failure explicit; retry/backoff belongs in the backend.
- Individual HTTP errors are logged and isolated. A panicking connection task
  stops the server and cancels other tasks.
- `.http1_half_close(true)` supports peers that finish requests with write EOF
  and continue reading responses. It is disabled by default.

HTTP upgrades/WebSockets are not supported in this initial extraction: hyper's
upgrade I/O path requires `Send`.

`serve_connection(io, service)` is a low-level escape hatch for adapters that own
their accept/task lifecycle. The DPDK axum and tonic wrappers instead delegate
to the tracked server: they now return `Result`, drain on shutdown and propagate
terminal accept errors rather than retrying them indefinitely. DPDK's
`TcpListener` implements the incoming connection-result stream directly.

## Tonic gRPC

Enable the `tonic` feature to use an existing HTTP/2 connection with generated
tonic clients:

```rust,ignore
let connection = http_local::Connection::http2(io).await?;
let channel = http_local::tonic::Channel::new(connection, endpoint)?;
let mut client = GreeterClient::new(channel);
let response = client.say_hello(request).await?;
```

The channel supplies the origin for tonic's path-only request URIs and delegates
Tower readiness to hyper. It does not dial, perform TLS, or create another
driver. Construction rejects HTTP/1 connections, missing origins, unsupported
URI schemes and URI user information. `https` origins require the backend to
supply TLS-connected I/O; the scheme alone does not enable encryption.

`Channel` is worker-local and not `Clone`, matching the original DPDK channel.
Its errors and response futures use the shared HTTP types. Tonic's own
generated-handler, message and service bounds remain unchanged.
Dropping the channel or generated client follows the same Hyper-style lifetime
semantics; outstanding response streams are not forcibly aborted.

For servers, pass `tonic::service::Routes` and incoming connection results:

```rust,ignore
http_local::tonic::serve(incoming, routes)
    .with_graceful_shutdown(shutdown)
    .await?;
```

This is the same tracked HTTP server and shutdown policy described above. OS
thread bridges and tonic's native `transport` APIs remain backend-specific.
