//! Local DpdkApp mock-ring and Tokio Linux loopback benchmark.

mod client;
mod loopback;
mod samples;

use clap::{Parser, ValueEnum};
use dpdk_net::Result;
use dpdk_net::api::rte::pktmbuf::{MemPool, MemPoolConfig};
use dpdk_net::api::rte::thread::{ThreadRegistration, set_cpu_affinity};
use dpdk_net::socket::{TcpListener, UdpSocket};
use dpdk_net_test::eal::{allowed_cpus, init_eal};
use dpdk_net_test::mock::RingPort;
use dpdk_net_test::watchdog::Watchdog;
use dpdk_net_util::{DpdkApp, PollMode, RssProfile, WorkerContext};
use nix::{libc, time::ClockId};
use serde_json::Value;
use smoltcp::wire::Ipv4Address;
use std::num::NonZeroU32;
use std::sync::{Arc, mpsc};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::compat::FuturesAsyncReadCompatExt;

const SERVER: Ipv4Address = Ipv4Address::new(10, 77, 0, 1);
const CLIENT: Ipv4Address = Ipv4Address::new(10, 77, 0, 2);
const PORT: u16 = 8080;
const TCP_BUFFER: usize = 8192;
const WARMUP: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Backend {
    Dpdk,
    Tokio,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Protocol {
    Tcp,
    Udp,
    TcpBulk,
    Idle,
}

#[derive(Clone, Copy, Default, ValueEnum)]
enum Mode {
    #[default]
    Busy,
    Interrupt,
    Adaptive,
}

#[derive(Parser, Clone, Copy)]
#[command(about = "Compare DpdkApp mock rings and Tokio loopback without a NIC, hugepages or root")]
struct Args {
    #[arg(long, value_enum, default_value = "dpdk")]
    backend: Backend,
    /// TCP/UDP echo, TCP download, or idle workers.
    #[arg(long, value_enum, default_value = "tcp")]
    protocol: Protocol,
    /// DPDK polling mode (default: busy). Not applicable to Tokio.
    #[arg(long, value_enum)]
    poll_mode: Option<Mode>,
    /// Consecutive idle reactor turns before arming RX (adaptive only, default: 64).
    #[arg(long, default_value_if("poll_mode", "adaptive", "64"))]
    idle_poll_threshold: Option<NonZeroU32>,
    /// Server workers. Traffic needs one additional allowed CPU.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=8))]
    queues: u16,
    /// Concurrent TCP connections or UDP source ports.
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u16).range(1..=128))]
    connections: u16,
    /// Echo message or bulk write size in bytes.
    #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(u16).range(1..=1400))]
    payload: u16,
    /// Measurement time after warmup, e.g. 500ms or 10s.
    #[arg(long, default_value = "10s", value_parser = duration)]
    duration: Duration,
}

fn duration(s: &str) -> Result<Duration> {
    let time = if let Some(ms) = s.strip_suffix("ms") {
        Duration::from_millis(ms.parse()?)
    } else {
        Duration::from_secs(s.strip_suffix('s').unwrap_or(s).parse()?)
    };
    if time.is_zero() || time > Duration::from_secs(3600) {
        return Err("duration must be between 1ms and 3600s".into());
    }
    Ok(time)
}

impl Args {
    fn dpdk_poll_mode(self) -> PollMode {
        match self.poll_mode.unwrap_or_default() {
            Mode::Busy => PollMode::Busy,
            Mode::Interrupt => PollMode::Interrupt,
            Mode::Adaptive => PollMode::Adaptive {
                idle_poll_threshold: self.idle_poll_threshold.expect("adaptive CLI default"),
            },
        }
    }
}

// Give the peer a clock it can sample without waking the worker.
fn ready(tx: &mpsc::Sender<ClockId>) -> Result<()> {
    let mut id = 0;
    let error = unsafe { libc::pthread_getcpuclockid(libc::pthread_self(), &mut id) };
    if error != 0 {
        return Err(std::io::Error::from_raw_os_error(error).into());
    }
    tx.send(ClockId::from(id))?;
    Ok(())
}

async fn serve_tcp(mut stream: impl AsyncRead + AsyncWrite + Unpin, args: Args) -> Result<()> {
    let mut data = vec![0x55; args.payload.into()];
    loop {
        if args.protocol == Protocol::Tcp {
            stream.read_exact(&mut data).await?;
        }
        stream.write_all(&data).await?;
    }
}

async fn serve(ctx: WorkerContext, args: Args, tx: mpsc::Sender<ClockId>) -> Result<()> {
    let flows = usize::from(args.connections);
    match args.protocol {
        Protocol::Idle => {
            ready(&tx)?;
            std::future::pending().await
        }
        Protocol::Udp => {
            let mut data = vec![0; args.payload.into()];
            let socket = UdpSocket::bind(&ctx.reactor, PORT, flows, flows, data.len())?;
            ready(&tx)?;
            loop {
                let (n, peer) = socket.recv_from(&mut data).await?;
                socket.send_to(&data[..n], peer.endpoint).await?;
            }
        }
        Protocol::Tcp | Protocol::TcpBulk => {
            let mut listener =
                TcpListener::bind_with_backlog(&ctx.reactor, PORT, TCP_BUFFER, TCP_BUFFER, flows)?;
            let mut tasks = JoinSet::new();
            ready(&tx)?;
            loop {
                tokio::select! {
                    stream = listener.accept() => {
                        tasks.spawn_local(serve_tcp(stream?.compat(), args));
                    }
                    Some(result) = tasks.join_next(), if !tasks.is_empty() => result??,
                }
            }
        }
    }
}

fn measure(
    args: Args,
    server: &RingPort,
    peer: &RingPort,
    pool: &Arc<MemPool>,
    clocks: &[ClockId],
) -> Result<Value> {
    let mut client = client::Client::new(args, server, peer, pool)?;
    client.warm_up()?;
    let interrupts = || {
        server
            .rx
            .iter()
            .map(|ring| ring.rx_interrupt_count())
            .sum::<usize>()
    };
    let before = interrupts();
    client.samples.begin(clocks)?;
    if args.protocol == Protocol::Idle {
        std::thread::sleep(args.duration);
    } else {
        while client.samples.start.elapsed() < args.duration {
            client.poll()?;
        }
    }
    client
        .samples
        .report(args, clocks, Some(interrupts() - before))
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.backend == Backend::Tokio && args.poll_mode.is_some() {
        return Err("--poll-mode only applies to --backend dpdk".into());
    }
    if args.idle_poll_threshold.is_some() && !matches!(args.poll_mode, Some(Mode::Adaptive)) {
        return Err("--idle-poll-threshold requires --poll-mode adaptive".into());
    }
    let cpus = allowed_cpus()?;
    let workers = cpus
        .get(..usize::from(args.queues))
        .ok_or("Not enough allowed CPUs for server workers")?;
    let peer_cpu =
        if args.protocol == Protocol::Idle {
            None
        } else {
            Some(*cpus.get(usize::from(args.queues)).ok_or(
                "Traffic requires one allowed CPU per server queue plus one for the client",
            )?)
        };
    let _watchdog = Watchdog::new(args.duration + Duration::from_secs(20))?;
    let report = match args.backend {
        Backend::Dpdk => {
            let _eal = init_eal(&format!("bench_{}", std::process::id()), args.queues)?;
            run_dpdk(args, peer_cpu)?
        }
        Backend::Tokio => loopback::run(args, workers, peer_cpu)?,
    };
    println!("{report}");
    Ok(())
}

fn run_dpdk(args: Args, peer_cpu: Option<usize>) -> Result<Value> {
    let pool = Arc::new(MemPool::create(
        "bench_pool",
        &MemPoolConfig::new()
            .num_mbufs(8191)
            .cache_size(0)
            .data_room_size(2176),
    )?);
    let mut server = RingPort::new("server", args.queues, 4096, &pool, None)?;
    let mut peer = RingPort::new("client", 1, 4096, &pool, Some(&pool))?;
    peer.start(&pool)?;
    let mut app = DpdkApp::new()
        .eth_dev(server.dev.port_id())
        .poll_mode(args.dpdk_poll_mode())
        .ip(SERVER)
        .gateway(CLIENT)
        .mbufs_per_queue(1024)
        .descriptors(128, 128);
    if args.protocol == Protocol::Udp {
        // The default server profile hashes TCP only.
        app = app.udp_client_rss(RssProfile::new(c"net_mock"));
    }
    let (tx, rx) = mpsc::channel();
    let (stop, done) = watch::channel(());
    let report = std::thread::scope(|scope| -> Result<Value> {
        let (server, peer, pool) = (&server, &peer, &pool);
        let controller = scope.spawn(move || -> Result<Value> {
            // Dropping the only sender also wakes workers on peer error or panic.
            let _stop = stop;
            if let Some(cpu) = peer_cpu {
                set_cpu_affinity(cpu)?;
            }
            let _registration = ThreadRegistration::new()?;
            let mut clocks = Vec::new();
            for _ in 0..args.queues {
                clocks.push(rx.recv_timeout(Duration::from_secs(5))?);
            }
            measure(args, server, peer, pool, &clocks)
        });
        app.run(move |ctx| {
            let tx = tx.clone();
            let mut done = done.clone();
            async move {
                tokio::select! {
                    _ = done.changed() => {}
                    result = serve(ctx, args, tx) => result.expect("benchmark worker failed"),
                }
            }
        });
        controller.join().map_err(|_| "benchmark client panicked")?
    })?;
    server.close()?;
    peer.close()?;
    Ok(report)
}

#[test]
fn adaptive_cli_threshold() -> Result<()> {
    let adaptive = ["ring_bench", "--poll-mode", "adaptive"];
    let args = Args::try_parse_from(adaptive)?;
    assert_eq!(args.dpdk_poll_mode().idle_threshold().unwrap().get(), 64);
    let with_threshold =
        |value| Args::try_parse_from(adaptive.into_iter().chain(["--idle-poll-threshold", value]));
    assert_eq!(
        with_threshold("16")?
            .dpdk_poll_mode()
            .idle_threshold()
            .unwrap()
            .get(),
        16
    );
    assert!(with_threshold("0").is_err());
    Ok(())
}

#[test]
fn local_workload_reports() -> Result<()> {
    let cpus = allowed_cpus()?;
    let _watchdog = Watchdog::new(Duration::from_secs(35))?;
    let _eal = init_eal(&format!("smoke_{}", std::process::id()), 1)?;
    for (protocol, mode) in [
        ("tcp", "busy"),
        ("udp", "interrupt"),
        ("tcp-bulk", "adaptive"),
        ("idle", "interrupt"),
    ] {
        let args = Args::try_parse_from([
            "ring_bench",
            "--protocol",
            protocol,
            "--poll-mode",
            mode,
            "--duration",
            "100ms",
            "--connections",
            "1",
            "--payload",
            "127",
        ])?;
        let report = run_dpdk(args, cpus.get(1).copied())?;
        check_report(&report, protocol);
        assert_eq!(report["backend"], "dpdk");
        assert_eq!(report["poll_mode"], mode);
        if mode == "adaptive" {
            assert_eq!(report["idle_poll_threshold"], 64);
        } else {
            assert!(report["idle_poll_threshold"].is_null());
        }
        if mode == "busy" || protocol == "idle" {
            assert_eq!(report["rx_interrupts"], 0);
        }
    }
    Ok(())
}

#[test]
fn loopback_workload_reports() -> Result<()> {
    let cpus = allowed_cpus()?;
    let _watchdog = Watchdog::new(Duration::from_secs(35))?;
    for protocol in ["tcp", "udp", "tcp-bulk", "idle"] {
        let args = Args::try_parse_from([
            "ring_bench",
            "--backend",
            "tokio",
            "--protocol",
            protocol,
            "--duration",
            "100ms",
            "--connections",
            "4",
            "--payload",
            "127",
        ])?;
        let report = loopback::run(args, &cpus[..1], cpus.get(1).copied())?;
        check_report(&report, protocol);
        assert_eq!(report["backend"], "tokio");
        assert!(report["poll_mode"].is_null());
        assert!(report["rx_interrupts"].is_null());
    }
    Ok(())
}

#[cfg(test)]
fn check_report(report: &Value, protocol: &str) {
    let bytes = report["bytes_received"].as_u64().unwrap();
    assert_eq!(bytes == 0, protocol == "idle");
    assert!(report["duration_secs"].as_f64().unwrap() >= 0.1);
    for key in ["client_cpu_percent", "server_cpu_percent"] {
        let usage = report[key].as_f64().unwrap();
        assert!(usage >= 0.0 && (protocol == "idle" || usage > 0.0));
    }
    if matches!(protocol, "tcp" | "udp") {
        assert_eq!(bytes, report["requests"].as_u64().unwrap() * 127);
        let latency = &report["latency_us"];
        let median = latency["p50"].as_f64().unwrap();
        assert!(median > 0.0 && latency["p99"].as_f64().unwrap() >= median);
    } else {
        assert!(report.get("latency_us").is_none());
    }
}
