//! Async UDP socket implementation

use crate::device::DpdkDevice;
use crate::runtime::{ReactorHandle, ReactorInner};
use crate::socket::ConnectError;
use smoltcp::iface::SocketHandle;
use smoltcp::phy::Device;
use smoltcp::socket::udp::{self, BindError, RecvError, SendError, UdpMetadata};
use smoltcp::wire::{IpAddress, IpEndpoint};
use std::cell::RefCell;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

/// Largest unfragmented UDP payload on the supported IPv4/1500-byte MTU profile.
pub const MAX_UDP_DATAGRAM_SIZE: usize = 1472;
const FILTER_BATCH: usize = 32;

/// An async UDP socket.
///
/// Similar to `std::net::UdpSocket`, this represents a UDP socket that can
/// send and receive datagrams asynchronously.
///
/// Unlike TCP, UDP is connectionless. You can send to and receive from
/// any endpoint without establishing a connection first.
pub struct UdpSocket {
    handle: SocketHandle,
    reactor: Rc<RefCell<ReactorInner<DpdkDevice>>>,
    peer: Option<IpEndpoint>,
}

impl UdpSocket {
    fn socket(
        rx_buffer_packets: usize,
        tx_buffer_packets: usize,
        max_packet_size: usize,
    ) -> udp::Socket<'static> {
        let rx_buffer = udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; rx_buffer_packets],
            vec![0; rx_buffer_packets * max_packet_size],
        );
        let tx_buffer = udp::PacketBuffer::new(
            vec![udp::PacketMetadata::EMPTY; tx_buffer_packets],
            vec![0; tx_buffer_packets * max_packet_size],
        );
        udp::Socket::new(rx_buffer, tx_buffer)
    }

    /// Creates a new UDP socket bound to the specified port.
    ///
    /// # Arguments
    /// * `handle` - The reactor handle
    /// * `port` - The local port to bind to
    /// * `rx_buffer_packets` - Number of packets the receive buffer can hold
    /// * `tx_buffer_packets` - Number of packets the transmit buffer can hold
    /// * `max_packet_size` - Maximum size of a single packet
    pub fn bind(
        handle: &ReactorHandle,
        port: u16,
        rx_buffer_packets: usize,
        tx_buffer_packets: usize,
        max_packet_size: usize,
    ) -> Result<Self, BindError> {
        let mut inner = handle.inner.borrow_mut();
        if inner.socket_scope_closed {
            return Err(BindError::InvalidState);
        }

        let mut socket = Self::socket(rx_buffer_packets, tx_buffer_packets, max_packet_size);
        socket.bind(port)?;
        let lease = inner
            .udp_ports
            .listen(inner.tcp_queue, port)
            .map_err(|error| {
                tracing::warn!(port, error = ?error, "UDP port reservation failed");
                BindError::InvalidState
            })?;
        let socket_handle = inner.sockets.add(socket);
        inner.udp_leases.insert(socket_handle, lease);

        Ok(UdpSocket {
            handle: socket_handle,
            reactor: handle.inner.clone(),
            peer: None,
        })
    }

    /// Associate one IPv4 peer and reserve an exclusive ephemeral UDP port.
    ///
    /// No packet is sent and no handshake occurs. Multi-queue clients require an
    /// independent UDP RSS policy. Replies are filtered by peer IP and port;
    /// sends to other peers are rejected. Close/drop immediately release the port.
    /// Finish application-level exchanges before closing: UDP has no delivery
    /// acknowledgment or graceful flush, and lost replies need application handling.
    pub fn connect(
        handle: &ReactorHandle,
        peer: IpEndpoint,
        rx_buffer_packets: usize,
        tx_buffer_packets: usize,
        max_packet_size: usize,
    ) -> io::Result<Self> {
        let mut inner = handle.inner.borrow_mut();
        if inner.socket_scope_closed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "reactor is shut down",
            ));
        }
        let policy = inner.udp_rss.clone();
        if let Some(policy) = &policy {
            if let Err(error) = policy.check_unchanged() {
                inner.udp_ports.close();
                return Err(connect_error(error));
            }
        } else if !inner
            .device
            .supports_active_open()
            .map_err(io::Error::from)?
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "multi-queue UDP clients require an independent UDP RSS policy",
            ));
        }
        #[allow(unreachable_patterns)]
        let remote = match peer.addr {
            IpAddress::Ipv4(address) => address,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "UDP clients require IPv4",
                ));
            }
        };
        if peer.port == 0
            || remote.is_unspecified()
            || remote.is_multicast()
            || remote.is_broadcast()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UDP peer must be unicast with a nonzero port",
            ));
        }
        let local = inner
            .iface
            .get_source_address_ipv4(&remote)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "no IPv4 source for UDP peer",
                )
            })?;
        if inner.iface.ip_addrs().iter().any(|cidr| {
            #[allow(unreachable_patterns)]
            match cidr {
                smoltcp::wire::IpCidr::Ipv4(cidr) => cidr.broadcast() == Some(remote),
                _ => false,
            }
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "UDP peer is a subnet broadcast",
            ));
        }
        if policy
            .as_ref()
            .is_some_and(|policy| policy.domain().1 != local)
        {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "UDP RSS policy does not match the source address",
            ));
        }
        if rx_buffer_packets == 0
            || tx_buffer_packets == 0
            || max_packet_size == 0
            || max_packet_size > MAX_UDP_DATAGRAM_SIZE
            || rx_buffer_packets.checked_mul(max_packet_size).is_none()
            || tx_buffer_packets.checked_mul(max_packet_size).is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid UDP client buffer sizes",
            ));
        }
        let occupied: Vec<_> = inner
            .sockets
            .iter()
            .filter_map(|(_, socket)| match socket {
                smoltcp::socket::Socket::Udp(socket) if socket.is_open() => {
                    Some(socket.endpoint().port)
                }
                _ => None,
            })
            .collect();
        let lease = inner
            .udp_ports
            .connect(inner.tcp_queue, 0, occupied, |port| {
                policy.as_ref().is_none_or(|policy| {
                    policy.reply_queue(remote, peer.port, port) == inner.tcp_queue
                })
            })
            .map_err(connect_error)?;
        let mut socket = Self::socket(rx_buffer_packets, tx_buffer_packets, max_packet_size);
        socket.bind((local, lease.port)).map_err(io::Error::other)?;
        let socket_handle = inner.sockets.add(socket);
        inner.udp_leases.insert(socket_handle, lease);
        Ok(Self {
            handle: socket_handle,
            reactor: handle.inner.clone(),
            peer: Some(peer),
        })
    }

    /// Get the underlying socket handle
    pub fn socket_handle(&self) -> SocketHandle {
        self.handle
    }

    /// Check whether the socket is open (bound to a port)
    pub fn is_open(&self) -> bool {
        let inner = self.reactor.borrow();
        if inner.socket_scope_closed {
            return false;
        }
        let socket = inner.sockets.get::<udp::Socket>(self.handle);
        socket.is_open()
    }

    /// Get the local endpoint this socket is bound to
    pub fn endpoint(&self) -> smoltcp::wire::IpListenEndpoint {
        let inner = self.reactor.borrow();
        if inner.socket_scope_closed {
            return 0.into();
        }
        let socket = inner.sockets.get::<udp::Socket>(self.handle);
        socket.endpoint()
    }

    /// The associated peer, or `None` for an unconnected/closed socket.
    pub fn peer_endpoint(&self) -> Option<IpEndpoint> {
        self.is_open().then_some(self.peer).flatten()
    }

    /// Queue one datagram for the associated peer.
    pub fn send<'a>(&'a self, data: &'a [u8]) -> UdpSendFuture<'a> {
        UdpSendFuture {
            socket: self,
            data,
            endpoint: self.peer,
        }
    }

    /// Receive one datagram, filtering foreign peers on a connected socket.
    pub async fn recv(&self, buf: &mut [u8]) -> Result<usize, RecvError> {
        self.recv_from(buf).await.map(|(length, _)| length)
    }

    /// Send a datagram to the specified endpoint asynchronously.
    ///
    /// Returns the number of bytes sent when the operation completes.
    pub fn send_to<'a>(&'a self, data: &'a [u8], endpoint: IpEndpoint) -> UdpSendFuture<'a> {
        UdpSendFuture {
            socket: self,
            data,
            endpoint: Some(endpoint),
        }
    }

    /// Receive a datagram asynchronously.
    ///
    /// Returns the number of bytes received and the source endpoint.
    pub fn recv_from<'a>(&'a self, buf: &'a mut [u8]) -> UdpRecvFuture<'a> {
        UdpRecvFuture { socket: self, buf }
    }

    /// Close the socket.
    pub fn close(&self) {
        let mut inner = self.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return;
        }
        let socket = inner.sockets.get_mut::<udp::Socket>(self.handle);
        socket.close();
        inner.udp_leases.remove(&self.handle);
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        let mut inner = self.reactor.borrow_mut();
        let socket = inner.sockets.get_mut::<udp::Socket>(self.handle);
        socket.close();
        inner.sockets.remove(self.handle);
        inner.udp_leases.remove(&self.handle);
    }
}

/// Future for sending UDP data
pub struct UdpSendFuture<'a> {
    socket: &'a UdpSocket,
    data: &'a [u8],
    endpoint: Option<IpEndpoint>,
}

impl Future for UdpSendFuture<'_> {
    type Output = Result<usize, SendError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut inner = self.socket.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return Poll::Ready(Err(SendError::Unaddressable));
        }
        let max_datagram = inner.device.capabilities().ip_mtu().saturating_sub(28);
        let socket = inner.sockets.get_mut::<udp::Socket>(self.socket.handle);
        let Some(endpoint) = self.endpoint else {
            return Poll::Ready(Err(SendError::Unaddressable));
        };
        if self.socket.peer.is_some_and(|peer| peer != endpoint)
            || (self.socket.peer.is_some()
                && self.data.len() > max_datagram.min(MAX_UDP_DATAGRAM_SIZE))
        {
            return Poll::Ready(Err(SendError::Unaddressable));
        }
        if self.data.len() > socket.payload_send_capacity() {
            return Poll::Ready(Err(SendError::BufferFull));
        }

        match socket.send_slice(self.data, endpoint) {
            Ok(()) => Poll::Ready(Ok(self.data.len())),
            Err(SendError::BufferFull) => {
                // Register waker and wait
                socket.register_send_waker(cx.waker());
                Poll::Pending
            }
            Err(e) => Poll::Ready(Err(e)),
        }
    }
}

/// Future for receiving UDP data
pub struct UdpRecvFuture<'a> {
    socket: &'a UdpSocket,
    buf: &'a mut [u8],
}

impl Future for UdpRecvFuture<'_> {
    type Output = Result<(usize, UdpMetadata), RecvError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut inner = self.socket.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return Poll::Ready(Err(RecvError::Exhausted));
        }
        let socket = inner.sockets.get_mut::<udp::Socket>(self.socket.handle);
        poll_receive(socket, self.socket.peer, self.buf, cx)
    }
}

fn poll_receive(
    socket: &mut udp::Socket<'_>,
    peer: Option<IpEndpoint>,
    buf: &mut [u8],
    cx: &mut Context<'_>,
) -> Poll<Result<(usize, UdpMetadata), RecvError>> {
    if !socket.is_open() {
        return Poll::Ready(Err(RecvError::Exhausted));
    }
    for _ in 0..FILTER_BATCH {
        match socket.recv() {
            Ok((data, metadata)) => {
                if peer.is_some_and(|peer| peer != metadata.endpoint) {
                    continue;
                }
                if data.len() > buf.len() {
                    return Poll::Ready(Err(RecvError::Truncated));
                }
                buf[..data.len()].copy_from_slice(data);
                return Poll::Ready(Ok((data.len(), metadata)));
            }
            Err(RecvError::Exhausted) => {
                socket.register_recv_waker(cx.waker());
                return Poll::Pending;
            }
            Err(error) => return Poll::Ready(Err(error)),
        }
    }
    if socket.can_recv() {
        cx.waker().wake_by_ref();
    } else {
        socket.register_recv_waker(cx.waker());
    }
    Poll::Pending
}

fn connect_error(error: ConnectError) -> io::Error {
    let (kind, message) = match error {
        ConnectError::Device(error) => return io::Error::from(error),
        ConnectError::RssChanged => (
            io::ErrorKind::Unsupported,
            "UDP RSS configuration changed; client admission is closed",
        ),
        ConnectError::Unsupported => (
            io::ErrorKind::Unsupported,
            "UDP client group admission is closed",
        ),
        ConnectError::NoEphemeralPorts => (
            io::ErrorKind::AddrNotAvailable,
            "no eligible ephemeral UDP port is available",
        ),
        ConnectError::AddrInUse => (io::ErrorKind::AddrInUse, "UDP local port is already in use"),
        ConnectError::WrongQueue => (
            io::ErrorKind::AddrNotAvailable,
            "UDP source port steers replies to another queue",
        ),
        ConnectError::InvalidState => (io::ErrorKind::InvalidInput, "invalid UDP socket state"),
        ConnectError::Unaddressable => (
            io::ErrorKind::AddrNotAvailable,
            "unaddressable UDP endpoint",
        ),
    };
    io::Error::new(kind, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::iface::{Config, Interface, SocketSet};
    use smoltcp::phy::{ChecksumCapabilities, Device, Loopback, Medium, TxToken};
    use smoltcp::time::Instant;
    use smoltcp::wire::{
        EthernetAddress, EthernetFrame, EthernetProtocol, IpCidr, IpProtocol, Ipv4Address,
        Ipv4Packet, Ipv4Repr, UdpPacket, UdpRepr,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    const LOCAL: Ipv4Address = Ipv4Address::new(192, 0, 2, 1);
    const REMOTE: Ipv4Address = Ipv4Address::new(192, 0, 2, 2);

    struct Network {
        device: Loopback,
        iface: Interface,
        sockets: SocketSet<'static>,
        handle: SocketHandle,
    }

    impl Network {
        fn new() -> Self {
            let mut device = Loopback::new(Medium::Ethernet);
            let mut iface = Interface::new(
                Config::new(EthernetAddress([2, 0, 0, 0, 0, 1]).into()),
                &mut device,
                Instant::from_millis(0),
            );
            iface.update_ip_addrs(|addresses| {
                addresses.push(IpCidr::new(LOCAL.into(), 24)).unwrap();
            });
            let mut socket = UdpSocket::socket(64, 1, 64);
            socket.bind(55000).unwrap();
            let mut sockets = SocketSet::new(vec![]);
            let handle = sockets.add(socket);
            Self {
                device,
                iface,
                sockets,
                handle,
            }
        }

        fn inject(&mut self, peer: IpEndpoint, data: &[u8]) {
            #[allow(unreachable_patterns)]
            let source = match peer.addr {
                IpAddress::Ipv4(source) => source,
                _ => panic!("IPv4 test peer required"),
            };
            let token = self.device.transmit(Instant::from_millis(0)).unwrap();
            token.consume(14 + 20 + 8 + data.len(), |bytes| {
                let mut ethernet = EthernetFrame::new_unchecked(bytes);
                ethernet.set_src_addr(EthernetAddress([2, 0, 0, 0, 0, 2]));
                ethernet.set_dst_addr(EthernetAddress([2, 0, 0, 0, 0, 1]));
                ethernet.set_ethertype(EthernetProtocol::Ipv4);
                let mut ip = Ipv4Packet::new_unchecked(ethernet.payload_mut());
                Ipv4Repr {
                    src_addr: source,
                    dst_addr: LOCAL,
                    next_header: IpProtocol::Udp,
                    payload_len: 8 + data.len(),
                    hop_limit: 64,
                }
                .emit(&mut ip, &ChecksumCapabilities::default());
                UdpRepr {
                    src_port: peer.port,
                    dst_port: 55000,
                }
                .emit(
                    &mut UdpPacket::new_unchecked(ip.payload_mut()),
                    &peer.addr,
                    &LOCAL.into(),
                    data.len(),
                    |payload| payload.copy_from_slice(data),
                    &ChecksumCapabilities::default(),
                );
            });
            self.iface
                .poll(Instant::from_millis(0), &mut self.device, &mut self.sockets);
        }

        fn receive(
            &mut self,
            buf: &mut [u8],
            waker: &Waker,
        ) -> Poll<Result<(usize, UdpMetadata), RecvError>> {
            poll_receive(
                self.sockets.get_mut::<udp::Socket>(self.handle),
                Some(IpEndpoint::new(REMOTE.into(), 9000)),
                buf,
                &mut Context::from_waker(waker),
            )
        }
    }

    #[test]
    fn foreign_peers_are_filtered_before_truncation_and_pending_preserves_future_data() {
        let mut network = Network::new();
        network.inject(IpEndpoint::new(REMOTE.into(), 9001), &[0; 32]);
        network.inject(
            IpEndpoint::new(Ipv4Address::new(192, 0, 2, 3).into(), 9000),
            &[0; 32],
        );
        let mut bytes = [0; 3];
        assert!(network.receive(&mut bytes, Waker::noop()).is_pending());
        network.inject(IpEndpoint::new(REMOTE.into(), 9000), b"udp");
        assert!(matches!(
            network.receive(&mut bytes, Waker::noop()),
            Poll::Ready(Ok((3, _)))
        ));
        assert_eq!(&bytes, b"udp");
        network.inject(IpEndpoint::new(REMOTE.into(), 9000), b"longer");
        assert!(matches!(
            network.receive(&mut bytes, Waker::noop()),
            Poll::Ready(Err(RecvError::Truncated))
        ));
    }

    #[test]
    fn filtering_yields_and_rewakes_without_treating_empty_datagrams_as_eof() {
        struct Counter(AtomicUsize);
        impl Wake for Counter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let counter = Arc::new(Counter(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut network = Network::new();
        for _ in 0..FILTER_BATCH + 1 {
            network.inject(IpEndpoint::new(REMOTE.into(), 9001), b"wrong");
        }
        network.inject(IpEndpoint::new(REMOTE.into(), 9000), &[]);
        assert!(network.receive(&mut [], &waker).is_pending());
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert!(matches!(
            network.receive(&mut [], &waker),
            Poll::Ready(Ok((0, _)))
        ));
    }
}
