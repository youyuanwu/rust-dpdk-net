//! Async TCP socket implementation

use crate::device::DpdkDevice;
use crate::runtime::{ReactorHandle, ReactorInner, TcpPortLease};
use futures_core::Stream;
use futures_io::{AsyncRead, AsyncWrite};
use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp::{self, RecvError, State};
use smoltcp::wire::IpAddress;
use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

/// Error initiating a TCP connection in a reactor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectError {
    /// The socket is not in a state that permits an active open.
    InvalidState,
    /// The local or remote endpoint is not usable for this connection.
    Unaddressable,
    /// The requested local TCP port is already reserved.
    AddrInUse,
    /// No free ephemeral port meets the connection's placement requirements.
    NoEphemeralPorts,
    /// Replies to the requested source port would reach a different RX queue.
    WrongQueue,
    /// The device's RSS settings changed, closing admission for new connections.
    RssChanged,
    /// Multi-queue active opens require shared port ownership and a reply steering policy.
    Unsupported,
    /// Reading device or RSS settings failed with the given DPDK error.
    Device(crate::api::Errno),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidState => f.write_str("invalid TCP socket state"),
            Self::Unaddressable => f.write_str("unaddressable TCP endpoint"),
            Self::AddrInUse => f.write_str("TCP local port is already in use"),
            Self::NoEphemeralPorts => f.write_str("no eligible ephemeral TCP port is available"),
            Self::WrongQueue => f.write_str("TCP source port steers replies to another RX queue"),
            Self::RssChanged => {
                f.write_str("TCP RSS configuration changed; active-open admission is closed")
            }
            Self::Unsupported => f.write_str(
                "multi-queue active-open ownership and reverse-flow steering are not configured",
            ),
            Self::Device(error) => {
                write!(f, "failed to query TCP device/RSS configuration: {error}")
            }
        }
    }
}

impl std::error::Error for ConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Device(error) => Some(error),
            _ => None,
        }
    }
}

impl From<tcp::ConnectError> for ConnectError {
    fn from(error: tcp::ConnectError) -> Self {
        match error {
            tcp::ConnectError::InvalidState => Self::InvalidState,
            tcp::ConnectError::Unaddressable => Self::Unaddressable,
        }
    }
}

impl From<ConnectError> for io::Error {
    fn from(error: ConnectError) -> Self {
        let kind = match error {
            ConnectError::InvalidState => io::ErrorKind::InvalidInput,
            ConnectError::Unaddressable
            | ConnectError::NoEphemeralPorts
            | ConnectError::WrongQueue => io::ErrorKind::AddrNotAvailable,
            ConnectError::AddrInUse => io::ErrorKind::AddrInUse,
            ConnectError::Unsupported | ConnectError::RssChanged => io::ErrorKind::Unsupported,
            ConnectError::Device(error) => io::Error::from(error).kind(),
        };
        io::Error::new(kind, error)
    }
}

/// Error binding a TCP listener in a reactor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenError {
    /// The socket cannot enter the listening state.
    InvalidState,
    /// The requested listen endpoint is not usable.
    Unaddressable,
    /// The requested TCP port is already reserved.
    AddrInUse,
}

impl fmt::Display for ListenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidState => "invalid TCP listener state",
            Self::Unaddressable => "unaddressable TCP listen endpoint",
            Self::AddrInUse => "TCP local port is already in use",
        })
    }
}

impl std::error::Error for ListenError {}

impl From<tcp::ListenError> for ListenError {
    fn from(error: tcp::ListenError) -> Self {
        match error {
            tcp::ListenError::InvalidState => Self::InvalidState,
            tcp::ListenError::Unaddressable => Self::Unaddressable,
        }
    }
}

/// A TCP stream between a local and a remote socket.
///
/// Similar to `std::net::TcpStream`, this represents a connected TCP socket
/// that can send and receive data asynchronously.
///
/// A `TcpStream` is created by either connecting to a remote endpoint via
/// [`TcpStream::connect`], or by accepting a connection from a [`TcpListener`].
pub struct TcpStream {
    pub(crate) handle: SocketHandle,
    pub(crate) reactor: Rc<RefCell<ReactorInner<DpdkDevice>>>,
}

impl TcpStream {
    /// Opens a TCP connection to a remote host.
    ///
    /// Returns an error if the connection cannot be initiated (e.g., invalid
    /// state, unspecified local/remote addresses, or port already in use).
    ///
    /// A zero `local_port` selects an unused ephemeral port (49152-65535).
    /// Ports are reserved across a configured worker group, including listeners
    /// and closing sockets. Without a shared group, ownership is reactor-local.
    ///
    /// Multi-queue devices and ARP-sharing reactors without a valid TCP RSS policy return
    /// [`ConnectError::Unsupported`] before allocating ports, buffers, or sockets.
    /// With a policy, ephemeral ports must steer replies to this queue; explicit
    /// ineligible ports return [`ConnectError::WrongQueue`].
    pub fn connect(
        handle: &ReactorHandle,
        remote_addr: IpAddress,
        remote_port: u16,
        local_port: u16,
        rx_buffer_size: usize,
        tx_buffer_size: usize,
    ) -> Result<Self, ConnectError> {
        let mut inner = handle.inner.borrow_mut();
        if inner.socket_scope_closed {
            return Err(ConnectError::InvalidState);
        }
        let policy = inner.tcp_rss.clone();
        if let Some(policy) = &policy {
            if let Err(error) = policy.check_unchanged() {
                inner.tcp_ports.close();
                return Err(error);
            }
        } else if !inner
            .device
            .supports_active_open()
            .map_err(ConnectError::Device)?
        {
            return Err(ConnectError::Unsupported);
        }
        let placement = if let Some(policy) = &policy {
            #[allow(unreachable_patterns)]
            let remote_ip = match remote_addr {
                IpAddress::Ipv4(ip) => ip,
                _ => return Err(ConnectError::Unaddressable),
            };
            let local_ip = inner
                .iface
                .get_source_address_ipv4(&remote_ip)
                .ok_or(ConnectError::Unaddressable)?;
            if policy.domain().1 != local_ip {
                return Err(ConnectError::Unaddressable);
            }
            Some((local_ip, remote_ip, policy))
        } else {
            None
        };
        let queue = inner.tcp_queue;
        let lease = inner.tcp_ports.connect(
            queue,
            local_port,
            ReactorInner::<DpdkDevice>::tcp_ports(&inner.sockets),
            |port| {
                placement.is_none_or(|(_, remote_ip, policy)| {
                    policy.reply_queue(remote_ip, remote_port, port) == queue
                })
            },
        );
        if matches!(lease, Err(ConnectError::WrongQueue)) {
            tracing::warn!(port = inner.device.tcp_queue().0, queue, local_port, remote_port,
                remote = %remote_addr, "TCP source port does not steer replies to the owning queue");
        }
        let lease = lease?;

        let rx_buffer = tcp::SocketBuffer::new(vec![0; rx_buffer_size]);
        let tx_buffer = tcp::SocketBuffer::new(vec![0; tx_buffer_size]);
        let mut socket = tcp::Socket::new(rx_buffer, tx_buffer);

        // Connect before adding to socket set
        if let Some((local_ip, _, _)) = placement {
            socket.connect(
                inner.iface.context(),
                (remote_addr, remote_port),
                (local_ip, lease.port),
            )?;
        } else {
            socket.connect(
                inner.iface.context(),
                (remote_addr, remote_port),
                lease.port,
            )?;
        }

        let socket_handle = inner.add_tcp_socket(socket, lease);

        Ok(TcpStream {
            handle: socket_handle,
            reactor: handle.inner.clone(),
        })
    }

    /// Create a TcpStream from an already-connected socket handle.
    ///
    /// This is used internally by TcpListener::accept().
    pub(crate) fn from_handle(
        handle: SocketHandle,
        reactor: Rc<RefCell<ReactorInner<DpdkDevice>>>,
    ) -> Self {
        TcpStream { handle, reactor }
    }

    /// Get the underlying socket handle
    pub fn socket_handle(&self) -> SocketHandle {
        self.handle
    }

    /// Disable Nagle's algorithm when `nodelay` is true, allowing small writes
    /// while earlier data is unacknowledged. Nagle is enabled by default.
    pub fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        let mut inner = self.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "reactor socket scope is closed",
            ));
        }
        let socket = inner.sockets.get_mut::<tcp::Socket>(self.handle);
        socket.set_nagle_enabled(!nodelay);
        Ok(())
    }

    /// Check if the stream is connected (in Established state)
    pub fn is_connected(&self) -> bool {
        let inner = self.reactor.borrow();
        if inner.socket_scope_closed {
            return false;
        }
        let socket = inner.sockets.get::<tcp::Socket>(self.handle);
        socket.state() == State::Established
    }

    /// Check if the stream is active (exchanging data)
    pub fn is_active(&self) -> bool {
        let inner = self.reactor.borrow();
        if inner.socket_scope_closed {
            return false;
        }
        let socket = inner.sockets.get::<tcp::Socket>(self.handle);
        socket.is_active()
    }

    /// Get the current socket state
    pub fn state(&self) -> State {
        let inner = self.reactor.borrow();
        if inner.socket_scope_closed {
            return State::Closed;
        }
        let socket = inner.sockets.get::<tcp::Socket>(self.handle);
        socket.state()
    }

    /// Send all data asynchronously (write-all semantics).
    ///
    /// Returns the total number of bytes sent when all data has been written.
    pub async fn send(&self, data: &[u8]) -> io::Result<usize> {
        let mut offset = 0;
        while offset < data.len() {
            let n = std::future::poll_fn(|cx| self.poll_send(cx, &data[offset..])).await?;
            offset += n;
        }
        Ok(data.len())
    }

    /// Receive data asynchronously.
    ///
    /// Returns the number of bytes received when the operation completes.
    /// Returns `Ok(0)` if the connection was closed gracefully (EOF).
    pub async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        std::future::poll_fn(|cx| self.poll_recv(cx, buf)).await
    }

    /// Wait for the connection to be fully established
    ///
    /// This is useful after `connect()` to wait for the TCP handshake to complete.
    pub fn wait_connected(&self) -> WaitConnectedFuture<'_> {
        WaitConnectedFuture { socket: self }
    }

    /// Close the stream gracefully and wait for shutdown to complete.
    ///
    /// Initiates a graceful shutdown (FIN) and waits until the connection
    /// reaches the Closed or TimeWait state. The reactor retains dropped
    /// TIME_WAIT sockets until smoltcp expires them before allowing port reuse.
    pub async fn close(&self) -> io::Result<()> {
        std::future::poll_fn(|cx| self.poll_close_io(cx)).await
    }

    /// Abort the connection immediately
    ///
    /// This sends a RST and terminates the connection.
    pub fn abort(&self) {
        let mut inner = self.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return;
        }
        let socket = inner.sockets.get_mut::<tcp::Socket>(self.handle);
        socket.abort();
    }

    /// Poll for reading data from the socket.
    ///
    /// This is the core poll implementation used by both [`AsyncRead`] and [`recv`](Self::recv).
    fn poll_recv(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let mut inner = self.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "reactor socket scope is closed",
            )));
        }
        let socket = inner.sockets.get_mut::<tcp::Socket>(self.handle);

        match socket.recv_slice(buf) {
            Ok(0) => {
                socket.register_recv_waker(cx.waker());
                Poll::Pending
            }
            Ok(n) => Poll::Ready(Ok(n)),
            Err(RecvError::Finished) => Poll::Ready(Ok(0)),
            Err(RecvError::InvalidState) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "socket in invalid state for receiving",
            ))),
        }
    }

    /// Poll for writing data to the socket.
    ///
    /// This is the core poll implementation used by both [`AsyncWrite`] and [`send`](Self::send).
    fn poll_send(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let mut inner = self.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "reactor socket scope is closed",
            )));
        }
        let socket = inner.sockets.get_mut::<tcp::Socket>(self.handle);

        match socket.send_slice(buf) {
            Ok(0) if !buf.is_empty() => {
                socket.register_send_waker(cx.waker());
                Poll::Pending
            }
            Ok(n) => Poll::Ready(Ok(n)),
            Err(tcp::SendError::InvalidState) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "socket in invalid state for sending",
            ))),
        }
    }

    /// Poll for flushing the send buffer.
    fn poll_flush_io(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let inner = self.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "reactor socket scope is closed",
            )));
        }
        let socket = inner.sockets.get::<tcp::Socket>(self.handle);

        if socket.send_queue() == 0 {
            Poll::Ready(Ok(()))
        } else {
            drop(inner);
            let mut inner = self.reactor.borrow_mut();
            let socket = inner.sockets.get_mut::<tcp::Socket>(self.handle);
            socket.register_send_waker(cx.waker());
            Poll::Pending
        }
    }

    /// Poll for graceful connection close.
    fn poll_close_io(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        {
            let mut inner = self.reactor.borrow_mut();
            if inner.socket_scope_closed {
                return Poll::Ready(Ok(()));
            }
            let socket = inner.sockets.get_mut::<tcp::Socket>(self.handle);

            match socket.state() {
                State::Closed | State::TimeWait => return Poll::Ready(Ok(())),
                State::FinWait1 | State::FinWait2 | State::Closing | State::LastAck => {}
                _ => socket.close(),
            }
        }

        {
            let mut inner = self.reactor.borrow_mut();
            let socket = inner.sockets.get_mut::<tcp::Socket>(self.handle);

            match socket.state() {
                State::Closed | State::TimeWait => Poll::Ready(Ok(())),
                _ => {
                    socket.register_send_waker(cx.waker());
                    Poll::Pending
                }
            }
        }
    }
}

impl AsyncRead for TcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_recv(cx, buf)
    }
}

impl AsyncWrite for TcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_send(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush_io(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_close_io(cx)
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        self.reactor.borrow_mut().retire_tcp_socket(self.handle);
    }
}

/// A TCP socket server, listening for connections.
///
/// Similar to `std::net::TcpListener`, this listens for incoming TCP connections.
/// Use [`TcpListener::accept`] or its [`Stream`] implementation to accept connections.
/// The stream yields connection results and does not end while the listener is
/// alive; accept failures remain explicit errors.
///
/// Internally maintains multiple listening sockets (based on backlog) to handle
/// concurrent connection attempts. This ensures there's always at least one socket
/// ready to receive incoming SYN packets.
pub struct TcpListener {
    /// Pool of sockets for handling concurrent connections
    handles: Vec<SocketHandle>,
    reactor: Rc<RefCell<ReactorInner<DpdkDevice>>>,
    port: u16,
    rx_buffer_size: usize,
    tx_buffer_size: usize,
    lease: Rc<TcpPortLease>,
}

impl TcpListener {
    /// Creates a new TcpListener bound to the specified port with default backlog of 2.
    ///
    /// Similar to `std::net::TcpListener::bind()`.
    pub fn bind(
        handle: &ReactorHandle,
        port: u16,
        rx_buffer_size: usize,
        tx_buffer_size: usize,
    ) -> Result<Self, ListenError> {
        Self::bind_with_backlog(handle, port, rx_buffer_size, tx_buffer_size, 2)
    }

    /// Creates a new TcpListener with a specified backlog size.
    ///
    /// The backlog determines how many simultaneous connection attempts can be
    /// handled before `accept()` is called. For a single-threaded server, set
    /// this to the maximum expected burst of concurrent connections.
    pub fn bind_with_backlog(
        handle: &ReactorHandle,
        port: u16,
        rx_buffer_size: usize,
        tx_buffer_size: usize,
        backlog: usize,
    ) -> Result<Self, ListenError> {
        let backlog = backlog.max(1); // At least 1 socket
        let mut inner = handle.inner.borrow_mut();
        if inner.socket_scope_closed {
            return Err(ListenError::InvalidState);
        }
        if inner.tcp_port_in_use(port) {
            return Err(ListenError::AddrInUse);
        }
        let lease = inner.tcp_ports.listen(inner.tcp_queue, port)?;
        let mut sockets = Vec::with_capacity(backlog);
        for _ in 0..backlog {
            let mut socket = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; rx_buffer_size]),
                tcp::SocketBuffer::new(vec![0; tx_buffer_size]),
            );
            socket.listen(port)?;
            sockets.push(socket);
        }
        let mut handles = Vec::with_capacity(backlog);
        for socket in sockets {
            handles.push(inner.add_tcp_socket(socket, lease.clone()));
        }

        Ok(TcpListener {
            handles,
            reactor: handle.inner.clone(),
            port,
            rx_buffer_size,
            tx_buffer_size,
            lease,
        })
    }

    /// Create a new listening socket and add it to the reactor
    fn create_listening_socket(
        inner: &mut ReactorInner<DpdkDevice>,
        port: u16,
        rx_buffer_size: usize,
        tx_buffer_size: usize,
        lease: &Rc<TcpPortLease>,
    ) -> Result<SocketHandle, ListenError> {
        let rx_buffer = tcp::SocketBuffer::new(vec![0; rx_buffer_size]);
        let tx_buffer = tcp::SocketBuffer::new(vec![0; tx_buffer_size]);
        let mut socket = tcp::Socket::new(rx_buffer, tx_buffer);
        socket.listen(port)?;
        let handle = inner.add_tcp_socket(socket, lease.clone());
        Ok(handle)
    }

    /// Get the port this listener is bound to
    pub fn local_port(&self) -> u16 {
        self.port
    }

    /// Accept a new incoming connection.
    ///
    /// This waits for a client to connect and returns a `TcpStream` for the
    /// accepted connection. The listener remains valid and can accept more
    /// connections, similar to `std::net::TcpListener::accept()`.
    pub fn accept(&mut self) -> AcceptFuture<'_> {
        AcceptFuture { listener: self }
    }

    /// Check if a connection is pending (ready to be accepted)
    pub fn is_pending(&self) -> bool {
        let inner = self.reactor.borrow();
        if inner.socket_scope_closed {
            return false;
        }
        self.handles.iter().any(|&h| {
            let socket = inner.sockets.get::<tcp::Socket>(h);
            matches!(socket.state(), State::SynReceived | State::Established)
        })
    }

    /// Get the states of the internal sockets (for debugging)
    pub fn states(&self) -> Vec<State> {
        let inner = self.reactor.borrow();
        if inner.socket_scope_closed {
            return vec![State::Closed; self.handles.len()];
        }
        self.handles
            .iter()
            .map(|&h| inner.sockets.get::<tcp::Socket>(h).state())
            .collect()
    }

    /// Get the backlog size (number of listening sockets)
    pub fn backlog(&self) -> usize {
        self.handles.len()
    }
}

impl Stream for TcpListener {
    type Item = Result<TcpStream, ListenError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().accept()).poll(cx).map(Some)
    }
}

impl Drop for TcpListener {
    fn drop(&mut self) {
        let mut inner = self.reactor.borrow_mut();
        for &handle in &self.handles {
            inner.retire_tcp_socket(handle);
        }
    }
}

/// Future for accepting a connection on a TcpListener
///
/// When a connection is established, this future:
/// 1. Finds a socket that has reached Established state
/// 2. Takes it and wraps it in a `TcpStream`
/// 3. Creates a new listening socket to replace it
/// 4. Returns the `TcpStream`, leaving the listener ready for more connections
pub struct AcceptFuture<'a> {
    listener: &'a mut TcpListener,
}

impl<'a> Future for AcceptFuture<'a> {
    type Output = Result<TcpStream, ListenError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.listener.reactor.borrow().socket_scope_closed {
            return Poll::Ready(Err(ListenError::InvalidState));
        }

        // Find a socket that has an established connection
        let established_idx = {
            let inner = this.listener.reactor.borrow();

            // Find first established socket
            this.listener
                .handles
                .iter()
                .enumerate()
                .find_map(|(i, &h)| {
                    let socket = inner.sockets.get::<tcp::Socket>(h);
                    if socket.state() == State::Established {
                        Some(i)
                    } else {
                        None
                    }
                })
        };

        match established_idx {
            Some(idx) => {
                // Found an established connection
                let mut inner = this.listener.reactor.borrow_mut();

                // Get the connected socket handle
                let connected_handle = this.listener.handles[idx];

                // Create a new listening socket to replace it
                let new_handle = TcpListener::create_listening_socket(
                    &mut inner,
                    this.listener.port,
                    this.listener.rx_buffer_size,
                    this.listener.tx_buffer_size,
                    &this.listener.lease,
                )?;

                // Replace the connected handle with the new listening one
                this.listener.handles[idx] = new_handle;

                drop(inner);

                // Create a TcpStream from the connected socket
                let stream =
                    TcpStream::from_handle(connected_handle, this.listener.reactor.clone());

                Poll::Ready(Ok(stream))
            }
            None => {
                // No established connection yet
                let mut inner = this.listener.reactor.borrow_mut();

                // Check if all sockets are dead
                let all_dead = this.listener.handles.iter().all(|&h| {
                    let socket = inner.sockets.get::<tcp::Socket>(h);
                    matches!(socket.state(), State::Closed | State::TimeWait)
                });

                if all_dead {
                    return Poll::Ready(Err(ListenError::Unaddressable));
                }

                // Register wakers on all listening sockets and wait.
                // We use recv_waker because listening sockets transition to Established
                // when they receive packets (SYN → SYN-ACK → ACK), not when sending.
                for &handle in &this.listener.handles {
                    let socket = inner.sockets.get_mut::<tcp::Socket>(handle);
                    socket.register_recv_waker(cx.waker());
                }

                Poll::Pending
            }
        }
    }
}

/// Future for waiting until a stream is connected
pub struct WaitConnectedFuture<'a> {
    socket: &'a TcpStream,
}

impl<'a> Future for WaitConnectedFuture<'a> {
    type Output = Result<(), ()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut inner = self.socket.reactor.borrow_mut();
        if inner.socket_scope_closed {
            return Poll::Ready(Err(()));
        }
        let socket = inner.sockets.get_mut::<tcp::Socket>(self.socket.handle);

        // Check connection state
        match socket.state() {
            // Connected!
            State::Established => Poll::Ready(Ok(())),
            // Connection failed
            State::Closed | State::TimeWait => Poll::Ready(Err(())),
            // Still connecting - register waker and wait
            State::SynSent | State::SynReceived => {
                socket.register_send_waker(cx.waker());
                Poll::Pending
            }
            // Other states - keep waiting
            _ => {
                socket.register_send_waker(cx.waker());
                Poll::Pending
            }
        }
    }
}
