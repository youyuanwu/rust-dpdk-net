use super::{Args, CLIENT, PORT, Protocol, SERVER, TCP_BUFFER, WARMUP, samples::Samples};
use dpdk_net::Result;
use dpdk_net::api::rte::pktmbuf::MemPool;
use dpdk_net::api::rte::queue::{RxQueue, TxQueue};
use dpdk_net::device::DpdkDevice;
use dpdk_net_test::mock::RingPort;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Instant as NetworkInstant;
use smoltcp::wire::{EthernetAddress, IpCidr, IpEndpoint};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Flow {
    socket: SocketHandle,
    request: Vec<u8>,
    sent: Option<Instant>,
    received: usize,
}

pub(super) struct Client<'a> {
    server: &'a RingPort,
    peer: &'a RingPort,
    device: DpdkDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    flows: Vec<Flow>,
    protocol: Protocol,
    pub samples: Samples,
}

impl<'a> Client<'a> {
    pub fn new(
        args: Args,
        server: &'a RingPort,
        peer: &'a RingPort,
        pool: &Arc<MemPool>,
    ) -> Result<Self> {
        let mut device = DpdkDevice::new(
            RxQueue::new(peer.dev.port_id(), 0),
            TxQueue::new(peer.dev.port_id(), 0),
            pool.clone(),
            1500,
            2048,
        );
        let mut iface = Interface::new(
            Config::new(EthernetAddress([2, 0, 0, 0, 0, 2]).into()),
            &mut device,
            NetworkInstant::now(),
        );
        iface.update_ip_addrs(|addresses| {
            addresses.push(IpCidr::new(CLIENT.into(), 24)).unwrap();
        });
        let mut sockets = SocketSet::new(vec![]);
        let mut flows = Vec::new();
        for index in 0..args.connections {
            let port = 40000 + index;
            let socket = match args.protocol {
                Protocol::Idle => break,
                Protocol::Udp => {
                    let buffer = || {
                        udp::PacketBuffer::new(
                            vec![udp::PacketMetadata::EMPTY; 1],
                            vec![0; args.payload.into()],
                        )
                    };
                    let mut socket = udp::Socket::new(buffer(), buffer());
                    socket.bind(port)?;
                    sockets.add(socket)
                }
                Protocol::Tcp | Protocol::TcpBulk => {
                    let buffer = || tcp::SocketBuffer::new(vec![0; TCP_BUFFER]);
                    let mut socket = tcp::Socket::new(buffer(), buffer());
                    socket.set_ack_delay(None);
                    socket.connect(iface.context(), (SERVER, PORT), port)?;
                    sockets.add(socket)
                }
            };
            flows.push(Flow {
                socket,
                request: vec![index as u8; args.payload.into()],
                sent: None,
                received: 0,
            });
        }
        Ok(Self {
            server,
            peer,
            device,
            iface,
            sockets,
            flows,
            protocol: args.protocol,
            samples: Samples::new(args)?,
        })
    }

    pub fn warm_up(&mut self) -> Result<()> {
        if self.protocol == Protocol::Idle {
            std::thread::sleep(WARMUP);
            return Ok(());
        }
        let start = Instant::now();
        while self.samples.bytes.contains(&0) {
            if start.elapsed() >= Duration::from_secs(5) {
                return Err("Not all flows received data within five seconds".into());
            }
            self.poll()?;
        }
        let warmup = Instant::now();
        while warmup.elapsed() < WARMUP {
            self.poll()?;
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Result<()> {
        self.iface
            .poll(NetworkInstant::now(), &mut self.device, &mut self.sockets);
        while let Some(packet) = self.peer.tx[0].dequeue() {
            self.server
                .inject(packet)
                .map_err(|_| "server RX ring full")?;
        }
        for ring in &self.server.tx {
            while let Some(packet) = ring.dequeue() {
                self.peer.rx[0]
                    .enqueue(packet)
                    .map_err(|_| "client RX ring full")?;
            }
        }
        let endpoint = IpEndpoint::new(SERVER.into(), PORT);
        for (index, flow) in self.flows.iter_mut().enumerate() {
            match self.protocol {
                Protocol::Tcp | Protocol::TcpBulk => {
                    let socket = self.sockets.get_mut::<tcp::Socket>(flow.socket);
                    match socket.state() {
                        tcp::State::SynSent => continue,
                        tcp::State::Established => {}
                        state => return Err(format!("Unexpected TCP state: {state:?}").into()),
                    }
                    if self.protocol == Protocol::TcpBulk {
                        if socket.can_recv() {
                            self.samples.bytes[index] +=
                                socket.recv(|data| (data.len(), data.len() as u64))?;
                        }
                        continue;
                    }
                    if socket.can_recv() {
                        let expected = &flow.request[flow.received..];
                        flow.received += socket.recv(|data| {
                            if expected.starts_with(data) {
                                (data.len(), Ok(data.len()))
                            } else {
                                (0, Err("TCP echo payload mismatch"))
                            }
                        })??;
                    }
                }
                Protocol::Udp => {
                    let socket = self.sockets.get_mut::<udp::Socket>(flow.socket);
                    if socket.can_recv() {
                        let (data, meta) = socket.recv()?;
                        if meta.endpoint != endpoint || data != flow.request {
                            return Err("UDP echo source or payload mismatch".into());
                        }
                        flow.received = data.len();
                    }
                }
                Protocol::Idle => unreachable!(),
            }
            if flow.received == flow.request.len() {
                let sent = flow.sent.take().ok_or("Unsolicited echo")?;
                self.samples.echo(index, sent, flow.received)?;
                flow.received = 0;
                flow.request[0] = flow.request[0].wrapping_add(1);
            }
            if flow.sent.is_none() {
                flow.sent = Some(Instant::now());
                if self.protocol == Protocol::Udp {
                    self.sockets
                        .get_mut::<udp::Socket>(flow.socket)
                        .send_slice(&flow.request, endpoint)?;
                } else {
                    let socket = self.sockets.get_mut::<tcp::Socket>(flow.socket);
                    if socket.send_slice(&flow.request)? != flow.request.len() {
                        return Err("TCP send buffer too small for one echo request".into());
                    }
                }
            }
        }
        Ok(())
    }
}
