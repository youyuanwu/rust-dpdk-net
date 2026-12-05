#![cfg(feature = "http1")]

use std::cell::{Cell, RefCell};
use std::convert::Infallible;
use std::future::{Future, IntoFuture, pending};
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};
use futures_util::stream;
#[cfg(feature = "http2")]
use http_body_util::StreamBody;
use http_body_util::{BodyExt, Full};
use http_local::{Client, ClientError, Connection, HttpVersion, ServeError, serve};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::{Request, Response, Uri};
use tokio::io::DuplexStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::LocalSet;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};
use tower::service_fn;

struct LocalIo {
    inner: Compat<DuplexStream>,
    drops: Rc<Cell<usize>>,
}

impl AsyncRead for LocalIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buffer)
    }
}

impl AsyncWrite for LocalIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buffer)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

impl Drop for LocalIo {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

struct LocalBody {
    inner: Full<Bytes>,
    _local: Rc<()>,
}

struct FutureDrop(Rc<Cell<usize>>);

impl Drop for FutureDrop {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

impl Body for LocalBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

fn pair() -> (LocalIo, LocalIo, Rc<Cell<usize>>) {
    let (client, server) = tokio::io::duplex(1024);
    let server_drops = Rc::new(Cell::new(0));
    (
        LocalIo {
            inner: client.compat(),
            drops: Rc::new(Cell::new(0)),
        },
        LocalIo {
            inner: server.compat(),
            drops: server_drops.clone(),
        },
        server_drops,
    )
}

fn incoming(
    receiver: mpsc::Receiver<io::Result<LocalIo>>,
) -> impl Stream<Item = io::Result<LocalIo>> {
    stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|item| (item, receiver))
    })
}

fn request(path: &str) -> Request<LocalBody> {
    Request::post(format!("http://local.test{path}"))
        .body(LocalBody {
            inner: Full::new(Bytes::from_static(b"local body")),
            _local: Rc::new(()),
        })
        .unwrap()
}

async fn body(response: Response<Incoming>) -> Bytes {
    response.into_body().collect().await.unwrap().to_bytes()
}

async fn run_local(test: impl Future<Output = ()>) {
    LocalSet::new()
        .run_until(async {
            tokio::time::timeout(Duration::from_secs(5), test)
                .await
                .expect("local HTTP test timed out");
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn http1_keep_alive_with_local_io_bodies_and_service_futures() {
    run_local(async {
        let (client_io, server_io, drops) = pair();
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(server_io)).await.unwrap();
        let calls = Rc::new(Cell::new(0));
        let service_calls = calls.clone();
        let service = service_fn(move |request: Request<Incoming>| {
            let calls = service_calls.clone();
            async move {
                tokio::task::yield_now().await;
                calls.set(calls.get() + 1);
                let bytes = request.into_body().collect().await?.to_bytes();
                Ok::<_, hyper::Error>(Response::new(Full::new(bytes)))
            }
        });
        let (shutdown, signal) = oneshot::channel();
        let server = tokio::task::spawn_local(
            serve(incoming(receiver), service)
                .with_graceful_shutdown(async { signal.await.unwrap() })
                .into_future(),
        );
        let io = RefCell::new(Some(client_io));
        let client = Client::new(move |uri: Uri| {
            assert_eq!(uri.host(), Some("local.test"));
            let io = io.borrow_mut().take().unwrap();
            async move { Ok::<_, io::Error>(io) }
        });
        let mut connection = client
            .connect("http://local.test".parse().unwrap())
            .await
            .unwrap();
        for path in ["/first", "/second"] {
            assert_eq!(
                body(connection.send_request(request(path)).await.unwrap()).await,
                b"local body"[..],
            );
        }
        assert_eq!(calls.get(), 2);
        drop(connection);
        shutdown.send(()).unwrap();
        server.await.unwrap().unwrap();
        assert_eq!(drops.get(), 1);
    })
    .await;
}

#[cfg(feature = "http2")]
#[tokio::test(flavor = "current_thread")]
async fn http2_multiplexes_outstanding_requests_on_one_local_connection() {
    run_local(async {
        let (client_io, server_io, drops) = pair();
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(server_io)).await.unwrap();
        let (started, mut starts) = mpsc::channel(2);
        let (release, gate) = watch::channel(false);
        let local = Rc::new(());
        let service = service_fn(move |request: Request<Incoming>| {
            let started = started.clone();
            let mut gate = gate.clone();
            let local = local.clone();
            async move {
                started.send(request.uri().path().to_owned()).await.unwrap();
                gate.changed().await.unwrap();
                drop(local);
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"h2"))))
            }
        });
        let server = tokio::task::spawn_local(serve(incoming(receiver), service).into_future());
        let mut connection = Connection::http2(client_io).await.unwrap();
        let first = connection.send_request(request("/first"));
        let second = connection.send_request(request("/second"));
        let mut paths = [starts.recv().await.unwrap(), starts.recv().await.unwrap()];
        paths.sort();
        assert_eq!(paths, ["/first", "/second"]);
        release.send(true).unwrap();
        assert_eq!(body(first.await.unwrap()).await, b"h2"[..]);
        assert_eq!(body(second.await.unwrap()).await, b"h2"[..]);
        drop(connection);
        drop(sender);
        server.await.unwrap().unwrap();
        assert_eq!(drops.get(), 1);
    })
    .await;
}

#[cfg(feature = "http2")]
#[tokio::test(flavor = "current_thread")]
async fn dropping_http2_handle_preserves_a_streaming_response() {
    run_local(async {
        let (client_io, server_io, server_drops) = pair();
        let client_drops = client_io.drops.clone();
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(server_io)).await.unwrap();
        let (frames, frame_receiver) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(1);
        let response_body =
            StreamBody::new(stream::unfold(frame_receiver, |mut receiver| async move {
                receiver.recv().await.map(|frame| (frame, receiver))
            }));
        let response_body = Rc::new(RefCell::new(Some(response_body)));
        let service = service_fn(move |request: Request<Incoming>| {
            let response_body = response_body.borrow_mut().take().unwrap();
            async move {
                request.into_body().collect().await?;
                Ok::<_, hyper::Error>(Response::new(response_body))
            }
        });
        let server = tokio::task::spawn_local(serve(incoming(receiver), service).into_future());
        let mut connection = Connection::http2(client_io).await.unwrap();
        let mut response = connection.send_request(request("/stream")).await.unwrap();
        drop(connection);
        assert_eq!(client_drops.get(), 0);

        frames
            .send(Ok(Frame::data(Bytes::from_static(b"still streaming"))))
            .await
            .unwrap();
        let data = response
            .body_mut()
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert_eq!(data, b"still streaming"[..]);
        assert_eq!(client_drops.get(), 0);

        drop(response);
        drop(frames);
        drop(sender);
        server.await.unwrap().unwrap();
        while client_drops.get() == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(client_drops.get(), 1);
        assert_eq!(server_drops.get(), 1);
    })
    .await;
}

#[cfg(feature = "axum")]
#[tokio::test(flavor = "current_thread")]
async fn axum_and_one_shot_client_preserve_streaming_response_bodies() {
    run_local(async {
        let (client_io, server_io, drops) = pair();
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(server_io)).await.unwrap();
        let router = axum::Router::new().route(
            "/echo",
            axum::routing::post(|headers: axum::http::HeaderMap, bytes: Bytes| async move {
                assert_eq!(headers[axum::http::header::HOST], "local.test");
                bytes
            }),
        );
        let server = tokio::task::spawn_local(
            http_local::axum::serve(incoming(receiver), router).into_future(),
        );
        let io = RefCell::new(Some(client_io));
        let client = Client::new(move |_: Uri| {
            let io = io.borrow_mut().take().unwrap();
            async move { Ok::<_, io::Error>(io) }
        });
        let payload = Bytes::from(vec![b'x'; 16 * 1024]);
        let response = client
            .request(
                Request::post("http://local.test/echo")
                    .body(Full::new(payload.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(body(response).await, payload);
        drop(sender);
        server.await.unwrap().unwrap();
        assert_eq!(drops.get(), 1);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn graceful_shutdown_waits_for_an_active_response() {
    run_local(async {
        let (client_io, server_io, drops) = pair();
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(server_io)).await.unwrap();
        let (started, start) = oneshot::channel();
        let started = Rc::new(RefCell::new(Some(started)));
        let (release, gate) = watch::channel(false);
        let service = service_fn(move |_: Request<Incoming>| {
            let started = started.clone();
            let mut gate = gate.clone();
            async move {
                started.borrow_mut().take().unwrap().send(()).unwrap();
                gate.changed().await.unwrap();
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"drained"))))
            }
        });
        let (shutdown, signal) = oneshot::channel();
        let local_signal = Rc::new(());
        let server = tokio::task::spawn_local(
            serve(incoming(receiver), service)
                .with_graceful_shutdown(async move {
                    signal.await.unwrap();
                    drop(local_signal);
                })
                .into_future(),
        );
        let mut connection = Connection::http1(client_io).await.unwrap();
        let response = connection.send_request(request("/"));
        start.await.unwrap();
        shutdown.send(()).unwrap();
        sender.closed().await;
        assert!(!server.is_finished());
        assert_eq!(drops.get(), 0);
        release.send(true).unwrap();
        assert_eq!(body(response.await.unwrap()).await, b"drained"[..]);
        server.await.unwrap().unwrap();
        drop(connection);
        assert_eq!(drops.get(), 1);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_shutdown_deadline_cancels_and_joins_a_stalled_connection() {
    for version in [
        HttpVersion::Http1,
        #[cfg(feature = "http2")]
        HttpVersion::Http2,
    ] {
        run_local(async {
            let (client_io, server_io, drops) = pair();
            let (sender, receiver) = mpsc::channel(1);
            sender.send(Ok(server_io)).await.unwrap();
            let (started, start) = oneshot::channel();
            let started = Rc::new(RefCell::new(Some(started)));
            let handler_drops = Rc::new(Cell::new(0));
            let dropped = handler_drops.clone();
            let service = service_fn(move |_: Request<Incoming>| {
                let started = started.clone();
                let guard = FutureDrop(dropped.clone());
                async move {
                    let _guard = guard;
                    started.borrow_mut().take().unwrap().send(()).unwrap();
                    pending::<Result<Response<Full<Bytes>>, Infallible>>().await
                }
            });
            let (shutdown, signal) = oneshot::channel();
            let deadline = Duration::from_millis(20);
            let server = tokio::task::spawn_local(
                serve(incoming(receiver), service)
                    .with_graceful_shutdown(async { signal.await.unwrap() })
                    .with_shutdown_timeout(deadline)
                    .into_future(),
            );
            let mut connection = match version {
                HttpVersion::Http1 => Connection::http1(client_io).await.unwrap(),
                #[cfg(feature = "http2")]
                HttpVersion::Http2 => Connection::http2(client_io).await.unwrap(),
            };
            let response = connection.send_request(request("/"));
            start.await.unwrap();
            let shutdown_started = tokio::time::Instant::now();
            shutdown.send(()).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(1), server)
                .await
                .expect("drain deadline must bound shutdown")
                .unwrap();
            assert!(matches!(
                result,
                Err(ServeError::ShutdownTimeout { remaining: 1 })
            ));
            assert!(shutdown_started.elapsed() >= deadline);
            assert_eq!(drops.get(), 1);
            assert_eq!(handler_drops.get(), 1);
            assert!(response.await.is_err());
            drop(connection);
        })
        .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn terminal_accept_error_cancels_existing_connections_before_returning() {
    run_local(async {
        let (client_io, server_io, drops) = pair();
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(server_io)).await.unwrap();
        let (started, start) = oneshot::channel();
        let started = Rc::new(RefCell::new(Some(started)));
        let service = service_fn(move |_: Request<Incoming>| {
            let started = started.clone();
            async move {
                started.borrow_mut().take().unwrap().send(()).unwrap();
                pending::<Result<Response<Full<Bytes>>, Infallible>>().await
            }
        });
        let server = tokio::task::spawn_local(serve(incoming(receiver), service).into_future());
        let mut connection = Connection::http1(client_io).await.unwrap();
        let response = connection.send_request(request("/"));
        start.await.unwrap();
        sender
            .send(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "accept failed",
            )))
            .await
            .unwrap();
        let error = server.await.unwrap().unwrap_err();
        assert!(
            matches!(error, ServeError::Accept(ref e) if e.kind() == io::ErrorKind::BrokenPipe)
        );
        assert_eq!(drops.get(), 1);
        assert!(response.await.is_err());
        drop(connection);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancelling_server_future_does_not_leave_detached_connection_tasks() {
    run_local(async {
        let (client_io, server_io, drops) = pair();
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(server_io)).await.unwrap();
        let (started, start) = oneshot::channel();
        let started = Rc::new(RefCell::new(Some(started)));
        let service = service_fn(move |_: Request<Incoming>| {
            let started = started.clone();
            async move {
                started.borrow_mut().take().unwrap().send(()).unwrap();
                pending::<Result<Response<Full<Bytes>>, Infallible>>().await
            }
        });
        let server = tokio::task::spawn_local(serve(incoming(receiver), service).into_future());
        let mut connection = Connection::http1(client_io).await.unwrap();
        let response = connection.send_request(request("/"));
        start.await.unwrap();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        assert!(response.await.is_err());
        assert_eq!(drops.get(), 1);
        drop(connection);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn connector_errors_remain_backend_errors() {
    run_local(async {
        let client = Client::new(|_: Uri| async {
            Err::<LocalIo, _>(io::Error::new(io::ErrorKind::AddrNotAvailable, "no route"))
        });
        let error = match client.connect("http://local.test".parse().unwrap()).await {
            Ok(_) => panic!("connector should fail"),
            Err(error) => error,
        };
        assert!(matches!(error, ClientError::Connect(ref e) if e.kind() == io::ErrorKind::AddrNotAvailable));
        assert!(matches!(
            client.request(Request::new(Full::new(Bytes::new()))).await,
            Err(ClientError::MissingAuthority)
        ));
        assert!(matches!(
            client
                .request(
                    Request::get("http://user@local.test/")
                        .body(Full::new(Bytes::new()))
                        .unwrap()
                )
                .await,
            Err(ClientError::UnsupportedUserInfo)
        ));
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_panicking_task_during_drain_cancels_other_connections() {
    run_local(async {
        let (first_io, first_server_io, first_drops) = pair();
        let (second_io, second_server_io, second_drops) = pair();
        let (sender, receiver) = mpsc::channel(2);
        sender.send(Ok(first_server_io)).await.unwrap();
        sender.send(Ok(second_server_io)).await.unwrap();
        let (started, mut starts) = mpsc::channel(2);
        let (release, gate) = watch::channel(false);
        let local = Rc::new(());
        let service = service_fn(move |request: Request<Incoming>| {
            let started = started.clone();
            let mut gate = gate.clone();
            let local = local.clone();
            async move {
                started.send(()).await.unwrap();
                gate.changed().await.unwrap();
                drop(local);
                assert_ne!(request.uri().path(), "/panic", "test connection panic");
                pending::<Result<Response<Full<Bytes>>, Infallible>>().await
            }
        });
        let (shutdown, signal) = oneshot::channel();
        let server = tokio::task::spawn_local(
            serve(incoming(receiver), service)
                .with_graceful_shutdown(async { signal.await.unwrap() })
                .into_future(),
        );
        let mut first = Connection::http1(first_io).await.unwrap();
        let mut second = Connection::http1(second_io).await.unwrap();
        let first_response = first.send_request(request("/stall"));
        let second_response = second.send_request(request("/panic"));
        starts.recv().await.unwrap();
        starts.recv().await.unwrap();
        shutdown.send(()).unwrap();
        sender.closed().await;
        release.send(true).unwrap();
        assert!(matches!(server.await.unwrap(), Err(ServeError::Task(error)) if error.is_panic()));
        assert_eq!(first_drops.get(), 1);
        assert_eq!(second_drops.get(), 1);
        assert!(first_response.await.is_err());
        assert!(second_response.await.is_err());
        drop(first);
        drop(second);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn http1_half_close_can_preserve_a_response_after_write_eof() {
    run_local(async {
        let (client_io, server_io, drops) = pair();
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(server_io)).await.unwrap();
        let service = service_fn(|_: Request<Incoming>| async {
            tokio::task::yield_now().await;
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"half closed"))))
        });
        let server = tokio::task::spawn_local(
            serve(incoming(receiver), service)
                .http1_half_close(true)
                .into_future(),
        );
        use tokio_util::compat::FuturesAsyncReadCompatExt;
        let mut io = client_io.compat();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        io.write_all(b"GET / HTTP/1.1\r\nHost: local.test\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        io.shutdown().await.unwrap();
        let mut response = Vec::new();
        io.read_to_end(&mut response).await.unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200"));
        assert!(response.ends_with(b"half closed"));
        drop(sender);
        server.await.unwrap().unwrap();
        assert_eq!(drops.get(), 1);
    })
    .await;
}

#[cfg(feature = "tonic")]
mod grpc {
    use super::*;
    use http_local::tonic::{Channel, ChannelError, validate_endpoint};
    use tower::Service;

    #[derive(Clone, PartialEq, prost::Message)]
    struct EchoMessage {
        #[prost(string, tag = "1")]
        message: String,
    }

    struct EchoMethod;

    impl tonic::server::UnaryService<EchoMessage> for EchoMethod {
        type Response = EchoMessage;
        type Future = std::future::Ready<Result<tonic::Response<EchoMessage>, tonic::Status>>;

        fn call(&mut self, request: tonic::Request<EchoMessage>) -> Self::Future {
            let message = request.into_inner().message;
            std::future::ready(if message == "reject" {
                Err(tonic::Status::invalid_argument("rejected"))
            } else {
                Ok(tonic::Response::new(EchoMessage {
                    message: format!("echo: {message}"),
                }))
            })
        }
    }

    #[derive(Clone)]
    struct EchoService;

    impl tonic::server::NamedService for EchoService {
        const NAME: &'static str = "local.Echo";
    }

    impl Service<http::Request<tonic::body::Body>> for EchoService {
        type Response = http::Response<tonic::body::Body>;
        type Error = Infallible;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
            assert_eq!(request.uri().path(), "/local.Echo/Echo");
            assert_eq!(request.uri().scheme_str(), Some("http"));
            assert_eq!(request.uri().authority().unwrap(), "local.test:50051");
            Box::pin(async move {
                let codec = tonic_prost::ProstCodec::<EchoMessage, EchoMessage>::default();
                let mut grpc = tonic::server::Grpc::new(codec);
                Ok(grpc.unary(EchoMethod, request).await)
            })
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tonic_rpc_over_local_io_preserves_origin_and_grpc_status() {
        run_local(async {
            let (client_io, server_io, drops) = pair();
            let (sender, receiver) = mpsc::channel(1);
            sender.send(Ok(server_io)).await.unwrap();
            let (shutdown, signal) = oneshot::channel();
            let server = tokio::task::spawn_local(
                http_local::tonic::serve(
                    incoming(receiver),
                    tonic::service::Routes::new(EchoService),
                )
                .with_graceful_shutdown(async { signal.await.unwrap() })
                .into_future(),
            );
            let connection = Connection::http2(client_io).await.unwrap();
            let channel =
                Channel::new(connection, "http://local.test:50051".parse().unwrap()).unwrap();
            let mut grpc = tonic::client::Grpc::new(channel);
            grpc.ready().await.unwrap();
            let response = grpc
                .unary(
                    tonic::Request::new(EchoMessage {
                        message: "local".into(),
                    }),
                    http::uri::PathAndQuery::from_static("/local.Echo/Echo"),
                    tonic_prost::ProstCodec::<EchoMessage, EchoMessage>::default(),
                )
                .await
                .unwrap();
            assert_eq!(response.into_inner().message, "echo: local");

            grpc.ready().await.unwrap();
            let error = grpc
                .unary(
                    tonic::Request::new(EchoMessage {
                        message: "reject".into(),
                    }),
                    http::uri::PathAndQuery::from_static("/local.Echo/Echo"),
                    tonic_prost::ProstCodec::<EchoMessage, EchoMessage>::default(),
                )
                .await
                .unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
            assert_eq!(error.message(), "rejected");
            drop(grpc);
            shutdown.send(()).unwrap();
            server.await.unwrap().unwrap();
            assert_eq!(drops.get(), 1);
        })
        .await;
    }

    #[test]
    fn tonic_endpoints_require_a_supported_origin_without_user_information() {
        for endpoint in [
            "/local.Echo/Echo",
            "ftp://local.test",
            "http://user@local.test",
        ] {
            assert!(matches!(
                validate_endpoint(&endpoint.parse().unwrap()),
                Err(ChannelError::InvalidEndpoint(_))
            ));
        }
        for endpoint in [
            "http://local.test",
            "https://local.test:443",
            "http://[::1]:50051",
        ] {
            validate_endpoint(&endpoint.parse().unwrap()).unwrap();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tonic_channel_rejects_http1_and_an_invalid_endpoint() {
        run_local(async {
            let (client_io, server_io, _) = pair();
            let connection = Connection::http1(client_io).await.unwrap();
            assert!(matches!(
                Channel::new(connection, "http://local.test".parse().unwrap()),
                Err(ChannelError::Http2Required)
            ));
            drop(server_io);

            let (client_io, server_io, _) = pair();
            let connection = Connection::http2(client_io).await.unwrap();
            assert!(matches!(
                Channel::new(connection, "/relative".parse().unwrap()),
                Err(ChannelError::InvalidEndpoint(_))
            ));
            drop(server_io);
        })
        .await;
    }
}
