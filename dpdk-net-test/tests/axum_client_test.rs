//! Axum + HTTP Client Integration Test
//!
//! Validates the full stack: DpdkApp starts an axum server with `serve()`,
//! then an HTTP client (dpdk-net-util) sends a GET request and verifies
//! the response. Both server and client run on the same lcore.

use axum::Router;
use axum::routing::get;

use dpdk_net::api::rte::eal::EalBuilder;
use dpdk_net::socket::{ListenError, TcpListener, TcpStream};
use dpdk_net_test::watchdog::Watchdog;
use dpdk_net_tonic::axum::serve;
use dpdk_net_util::{DpdkApp, DpdkHttpClient, WorkerContext};

use http_body_util::BodyExt;
use http_local::ServeError;
use hyper::Request;
use hyper::body::Bytes;
use smoltcp::socket::tcp::State;
use smoltcp::wire::{IpAddress, Ipv4Address};
use std::time::{Duration, Instant};

use serial_test::serial;

const SERVER_IP: Ipv4Address = Ipv4Address::new(192, 168, 1, 1);
const GATEWAY_IP: Ipv4Address = Ipv4Address::new(192, 168, 1, 254);
const SERVER_PORT: u16 = 8080;
const CLIENT_PORT: u16 = 49152;

async fn hello() -> &'static str {
    "Hello from DPDK + Axum!"
}

async fn worker_main(ctx: WorkerContext) {
    println!(
        "Worker starting on lcore {} (queue {})",
        ctx.lcore.id(),
        ctx.queue_id,
    );

    let (slow_started_tx, mut slow_started_rx) = tokio::sync::mpsc::channel(1);
    let (release_slow, slow_gate) = tokio::sync::watch::channel(false);
    let app = Router::new()
        .route("/", get(hello))
        .route("/health", get(|| async { "OK" }))
        .route(
            "/slow",
            get(move || {
                let started = slow_started_tx.clone();
                let mut gate = slow_gate.clone();
                async move {
                    started
                        .send(())
                        .await
                        .expect("Slow request observer closed");
                    gate.changed().await.expect("Slow request gate closed");
                    "Drained"
                }
            }),
        );

    // Bind listener
    let listener =
        TcpListener::bind(&ctx.reactor, SERVER_PORT, 4096, 4096).expect("Failed to bind listener");
    println!("Server: listening on port {}", SERVER_PORT);

    // Spawn the axum server
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (shutdown_observed_tx, shutdown_observed_rx) = tokio::sync::oneshot::channel();
    let server_task = tokio::task::spawn_local(serve(listener, app, async {
        shutdown_rx.await.expect("Shutdown sender closed");
        shutdown_observed_tx
            .send(())
            .expect("Shutdown observer closed");
    }));

    // Give server a moment to start accepting
    tokio::task::yield_now().await;

    // --- HTTP client ---
    let client = DpdkHttpClient::new(ctx.reactor.clone());
    let mut conn = client
        .connect(IpAddress::Ipv4(SERVER_IP), SERVER_PORT, CLIENT_PORT)
        .await
        .expect("Client: connect failed");

    println!("Client: connected");

    // Send GET /
    let req = Request::get("/")
        .header("Host", "192.168.1.1:8080")
        .body(http_body_util::Empty::<Bytes>::new())
        .unwrap();
    let resp = conn
        .send_request(req)
        .await
        .expect("Client: request failed");

    println!("Client: response status = {}", resp.status());
    assert_eq!(resp.status(), 200);

    let body = resp
        .into_body()
        .collect()
        .await
        .expect("Client: body collect failed")
        .to_bytes();
    let body_str = std::str::from_utf8(&body).expect("Client: invalid utf8");
    println!("Client: body = '{}'", body_str);
    assert_eq!(body_str, "Hello from DPDK + Axum!");

    // Send GET /health
    let req = Request::get("/health")
        .header("Host", "192.168.1.1:8080")
        .body(http_body_util::Empty::<Bytes>::new())
        .unwrap();
    let resp = conn
        .send_request(req)
        .await
        .expect("Client: /health failed");

    assert_eq!(resp.status(), 200);
    let body = resp
        .into_body()
        .collect()
        .await
        .expect("Client: body collect failed")
        .to_bytes();
    assert_eq!(&body[..], b"OK");
    println!("Client: /health = OK");

    let request = Request::get("/slow")
        .header("Host", "192.168.1.1:8080")
        .body(http_body_util::Empty::<Bytes>::new())
        .unwrap();
    let response = conn.send_request(request);
    slow_started_rx
        .recv()
        .await
        .expect("Slow request not started");
    shutdown_tx
        .send(())
        .expect("Server shutdown receiver closed");
    shutdown_observed_rx.await.expect("Shutdown not observed");
    assert!(!server_task.is_finished(), "Active request must be drained");
    release_slow.send(true).expect("Slow request was cancelled");
    let body = response
        .await
        .expect("Draining request failed")
        .into_body()
        .collect()
        .await
        .expect("Draining body failed")
        .to_bytes();
    assert_eq!(body, b"Drained"[..]);
    server_task
        .await
        .expect("Server task panicked")
        .expect("Axum server failed");

    let listener =
        TcpListener::bind_with_backlog(&ctx.reactor, SERVER_PORT + 1, 4096, 4096, 1).unwrap();
    let peer = TcpStream::connect(
        &ctx.reactor,
        IpAddress::Ipv4(SERVER_IP),
        SERVER_PORT + 1,
        CLIENT_PORT + 1,
        4096,
        4096,
    )
    .unwrap();
    peer.wait_connected()
        .await
        .expect("Reset peer did not connect");
    wait_listener_state(&listener, State::Established).await;
    peer.abort();
    wait_listener_state(&listener, State::Closed).await;
    let result = serve(listener, Router::new(), std::future::pending::<()>()).await;
    assert!(matches!(
        result,
        Err(ServeError::Accept(ListenError::Unaddressable))
    ));
    println!("\n✓ Axum + Client test PASSED!");
}

async fn wait_listener_state(listener: &TcpListener, state: State) {
    let started = Instant::now();
    while listener.states() != [state] {
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Expected {state:?}, got {:?}",
            listener.states()
        );
        tokio::task::yield_now().await;
    }
}

#[test]
#[serial]
fn test_axum_serve_with_client() {
    println!("\n=== Axum + HTTP Client Test ===\n");
    let _watchdog = Watchdog::new(Duration::from_secs(20)).expect("Watchdog failed");

    let _eal = EalBuilder::new()
        .no_huge()
        .no_pci()
        .arg("--no-shconf")
        .arg("--no-telemetry")
        .core_list("0")
        .vdev("net_ring0")
        .init()
        .expect("Failed to initialize EAL");

    println!("EAL initialized");

    DpdkApp::new()
        .eth_dev(0)
        .ip(SERVER_IP)
        .gateway(GATEWAY_IP)
        .mbufs_per_queue(1024)
        .descriptors(128, 128)
        .run(worker_main);

    println!("\n=== Axum + HTTP Client Test Complete ===\n");
}
