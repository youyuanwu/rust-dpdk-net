use super::{Args, Protocol, TCP_BUFFER, WARMUP, ready, samples::Samples, serve_tcp};
use dpdk_net::Result;
use dpdk_net::api::rte::thread::set_cpu_affinity;
use nix::time::ClockId;
use serde_json::Value;
use socket2::{Domain, Socket, Type};
use std::cell::RefCell;
use std::net::{Ipv4Addr, SocketAddr};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::runtime::Builder;
use tokio::sync::watch;
use tokio::task::{JoinSet, LocalSet};
use tokio::time::sleep;

fn bind(args: Args, addr: &mut SocketAddr) -> Result<Option<Socket>> {
    let kind = match args.protocol {
        Protocol::Idle => return Ok(None),
        Protocol::Udp => Type::DGRAM,
        Protocol::Tcp | Protocol::TcpBulk => Type::STREAM,
    };
    let socket = Socket::new(Domain::IPV4, kind, None)?;
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&(*addr).into())?;
    // The first worker gets an ephemeral port; all others join its reuseport group.
    *addr = socket
        .local_addr()?
        .as_socket()
        .ok_or("Invalid loopback address")?;
    if kind == Type::STREAM {
        socket.listen(args.connections.into())?;
    }
    Ok(Some(socket))
}

async fn serve(args: Args, socket: Option<Socket>, tx: mpsc::Sender<ClockId>) -> Result<()> {
    let Some(socket) = socket else {
        ready(&tx)?;
        return std::future::pending().await;
    };
    if args.protocol == Protocol::Udp {
        let socket = UdpSocket::from_std(socket.into())?;
        let mut data = vec![0; args.payload.into()];
        ready(&tx)?;
        loop {
            let (n, peer) = socket.recv_from(&mut data).await?;
            socket.send_to(&data[..n], peer).await?;
        }
    }
    let listener = TcpListener::from_std(socket.into())?;
    let mut tasks = JoinSet::new();
    ready(&tx)?;
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                tasks.spawn(serve_tcp(accepted?.0, args));
            }
            Some(result) = tasks.join_next(), if !tasks.is_empty() => result??,
        }
    }
}

async fn flow(
    args: Args,
    addr: SocketAddr,
    index: usize,
    samples: Rc<RefCell<Samples>>,
) -> Result<()> {
    let mut request = vec![index as u8; args.payload.into()];
    let mut reply = vec![0; request.len()];
    if args.protocol == Protocol::Udp {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        socket.connect(addr).await?;
        loop {
            let sent = Instant::now();
            socket.send(&request).await?;
            let n = socket.recv(&mut reply).await?;
            if reply[..n] != request {
                return Err("UDP echo payload mismatch".into());
            }
            samples.borrow_mut().echo(index, sent, n)?;
            request[0] = request[0].wrapping_add(1);
        }
    }
    let mut stream = TcpStream::connect(addr).await?;
    if args.protocol == Protocol::TcpBulk {
        let mut data = vec![0; TCP_BUFFER];
        loop {
            let n = stream.read(&mut data).await?;
            if n == 0 {
                return Err("TCP download ended early".into());
            }
            samples.borrow_mut().bytes[index] += n as u64;
        }
    }
    loop {
        let sent = Instant::now();
        stream.write_all(&request).await?;
        stream.read_exact(&mut reply).await?;
        if request != reply {
            return Err("TCP echo payload mismatch".into());
        }
        samples.borrow_mut().echo(index, sent, reply.len())?;
        request[0] = request[0].wrapping_add(1);
    }
}

async fn measure(args: Args, clocks: &[ClockId], samples: &RefCell<Samples>) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while samples.borrow().bytes.contains(&0) {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .map_err(|_| "Not all flows received data within five seconds")?;
    sleep(WARMUP).await;
    samples.borrow_mut().begin(clocks)?;
    sleep(args.duration).await;
    samples.borrow().report(args, clocks, None)
}

pub(super) fn run(args: Args, cpus: &[usize], peer_cpu: Option<usize>) -> Result<Value> {
    let mut addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let local = LocalSet::new();
    // Keep client sockets open until the server has stopped accepting and writing.
    let mut clients = JoinSet::new();
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let (stop, done) = watch::channel(());
        let mut workers = Vec::new();
        for &cpu in cpus {
            let socket = bind(args, &mut addr)?;
            let tx = tx.clone();
            let mut done = done.clone();
            workers.push(scope.spawn(move || -> Result<()> {
                set_cpu_affinity(cpu)?;
                Builder::new_current_thread()
                    .enable_io()
                    .build()?
                    .block_on(async {
                        tokio::select! {
                            _ = done.changed() => Ok(()),
                            result = serve(args, socket, tx) => result,
                        }
                    })
            }));
        }
        drop(tx);
        let report = runtime.block_on(local.run_until(async {
            if let Some(cpu) = peer_cpu {
                set_cpu_affinity(cpu)?;
            }
            let mut clocks = Vec::new();
            for _ in cpus {
                clocks.push(rx.recv_timeout(Duration::from_secs(5))?);
            }
            let samples = Rc::new(RefCell::new(Samples::new(args)?));
            let flows = samples.borrow().bytes.len();
            for index in 0..flows {
                clients.spawn_local(flow(args, addr, index, samples.clone()));
            }
            tokio::select! {
                Some(result) = clients.join_next(), if !clients.is_empty() => {
                    result??;
                    Err("Loopback client exited early".into())
                }
                report = measure(args, &clocks, &samples) => report,
            }
        }));
        drop(stop);
        for worker in workers {
            worker.join().map_err(|_| "Loopback worker panicked")??;
        }
        report
    })
}
