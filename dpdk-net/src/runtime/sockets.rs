//! Socket ownership, retirement and shutdown for a single reactor.

use super::{ReactorInner, TcpPortLease, UdpPortLease};
use crate::device::DpdkDevice;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::phy::Device;
use smoltcp::socket::tcp;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Port leases follow socket entries rather than application handles. A TCP
/// tuple can remain reserved after drop while smoltcp completes the wire close.
#[derive(Default)]
pub(super) struct SocketOwnership {
    tcp_leases: HashMap<SocketHandle, Rc<TcpPortLease>>,
    udp_leases: HashMap<SocketHandle, Rc<UdpPortLease>>,
    /// Dropped TCP sockets awaiting close, TIME_WAIT expiry, or reset dispatch.
    pub(super) orphaned_closing: Vec<SocketHandle>,
    pub(super) stopped: bool,
}

impl<D: Device> ReactorInner<D> {
    /// Retained tuples own their ports even in Closed (pending RST) or TIME_WAIT.
    /// Closed accepted sockets keep stale listen metadata, so only Listen state
    /// may reserve a port without a connection tuple.
    pub(crate) fn tcp_ports(sockets: &SocketSet<'_>) -> impl Iterator<Item = u16> {
        sockets.iter().filter_map(|(_, socket)| {
            let smoltcp::socket::Socket::Tcp(socket) = socket else {
                return None;
            };
            match socket.local_endpoint() {
                Some(endpoint) => Some(endpoint.port),
                None if socket.state() == smoltcp::socket::tcp::State::Listen => {
                    Some(socket.listen_endpoint().port)
                }
                None => None,
            }
        })
    }

    pub(crate) fn tcp_port_in_use(&self, port: u16) -> bool {
        Self::tcp_ports(&self.sockets).any(|used| used == port)
    }

    pub(crate) fn add_tcp_socket(
        &mut self,
        socket: smoltcp::socket::tcp::Socket<'static>,
        lease: Rc<TcpPortLease>,
    ) -> SocketHandle {
        let handle = self.sockets.add(socket);
        self.ownership.tcp_leases.insert(handle, lease);
        handle
    }

    fn remove_tcp_socket(&mut self, handle: SocketHandle) {
        self.sockets.remove(handle);
        self.ownership.tcp_leases.remove(&handle);
    }

    fn can_reclaim(socket: &tcp::Socket<'_>) -> bool {
        // Closed can still have an RST pending; TIME_WAIT still owns its tuple.
        socket.state() == tcp::State::Closed && socket.local_endpoint().is_none()
    }

    fn close_tcp_socket(socket: &mut tcp::Socket<'_>, abort: bool) {
        use smoltcp::socket::tcp::State;

        if abort
            || !matches!(
                socket.state(),
                State::Closed
                    | State::TimeWait
                    | State::FinWait1
                    | State::FinWait2
                    | State::Closing
                    | State::LastAck
            )
        {
            socket.abort();
        }
    }

    /// Keep graceful close and TIME_WAIT running after the stream is dropped.
    /// Other live streams are aborted, then retained until smoltcp releases their tuple.
    pub(crate) fn retire_tcp_socket(&mut self, handle: SocketHandle) {
        if self.ownership.orphaned_closing.contains(&handle) {
            return;
        }
        if self.ownership.stopped {
            self.remove_tcp_socket(handle);
            return;
        }
        let socket = self.sockets.get_mut::<tcp::Socket>(handle);
        Self::close_tcp_socket(socket, false);
        if Self::can_reclaim(socket) {
            self.remove_tcp_socket(handle);
            return;
        }
        self.ownership.orphaned_closing.push(handle);
    }

    pub(super) fn shutdown_sockets(&mut self, abort: bool) {
        self.socket_scope_closed = true;
        if abort {
            self.tcp_ports.close();
            self.udp_ports.close();
        }
        self.ownership.udp_leases.clear();
        for (_, socket) in self.sockets.iter_mut() {
            match socket {
                smoltcp::socket::Socket::Tcp(socket) => Self::close_tcp_socket(socket, abort),
                smoltcp::socket::Socket::Udp(socket) => socket.close(),
            }
        }
        if abort {
            for handle in std::mem::take(&mut self.ownership.orphaned_closing) {
                self.remove_tcp_socket(handle);
            }
        }
    }

    pub(super) fn stop(&mut self) {
        self.ownership.stopped = true;
        self.shutdown_sockets(true);
    }

    /// Reclaim only sockets whose close or reset has released the connection tuple.
    pub(super) fn cleanup_orphaned(&mut self) {
        let sockets = &mut self.sockets;
        let leases = &mut self.ownership.tcp_leases;
        self.ownership.orphaned_closing.retain(|&handle| {
            if !Self::can_reclaim(sockets.get::<tcp::Socket>(handle)) {
                return true;
            }
            sockets.remove(handle);
            leases.remove(&handle);
            false
        });
    }

    pub(crate) fn add_udp_socket(
        &mut self,
        socket: smoltcp::socket::udp::Socket<'static>,
        lease: Rc<UdpPortLease>,
    ) -> SocketHandle {
        let handle = self.sockets.add(socket);
        self.ownership.udp_leases.insert(handle, lease);
        handle
    }

    /// UDP can release its port immediately, but the handle still needs its
    /// socket entry until drop so callers can observe the closed state.
    pub(crate) fn close_udp_socket(&mut self, handle: SocketHandle) {
        self.sockets
            .get_mut::<smoltcp::socket::udp::Socket>(handle)
            .close();
        self.ownership.udp_leases.remove(&handle);
    }

    pub(crate) fn remove_udp_socket(&mut self, handle: SocketHandle) {
        self.close_udp_socket(handle);
        self.sockets.remove(handle);
    }
}

/// Handle to the reactor for creating sockets
#[derive(Clone)]
pub struct ReactorHandle {
    pub(crate) inner: Rc<RefCell<ReactorInner<DpdkDevice>>>,
}

impl ReactorHandle {
    /// End this reactor's socket scope. New socket operations are rejected.
    ///
    /// Open TCP sockets are reset; already-closing TCP sockets retain their
    /// FIN/TIME_WAIT lifecycle. Keep polling until [`Self::cleanup_pending`]
    /// becomes false. UDP sockets are closed and their queued datagrams discarded.
    /// Handle-owned entries remain until their socket handles are dropped.
    pub fn shutdown_sockets(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.shutdown_sockets(false);
    }

    /// Reclaim socket and packet state after a failure or the final drain barrier.
    ///
    /// Closes TCP and UDP group admission permanently; no wire-close is guaranteed.
    /// Handle-owned entries remain until their socket handles are dropped.
    pub fn abort_sockets(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.stop();
        inner.device.discard_pending_packets();
    }

    /// Whether this reactor has closed its local socket scope to new sockets.
    pub fn is_shutdown(&self) -> bool {
        self.inner.borrow().socket_scope_closed
    }

    /// Number of handle-owned and abandoned sockets still retained.
    pub fn socket_count(&self) -> usize {
        self.inner.borrow().sockets.iter().count()
    }

    /// Whether abandoned sockets or buffered TX still need reactor polling.
    ///
    /// Handle-owned entries are not pending cleanup until their handles are dropped.
    pub fn cleanup_pending(&self) -> bool {
        let inner = self.inner.borrow();
        !inner.ownership.orphaned_closing.is_empty() || inner.device.has_pending_tx()
    }

    /// Whether dropped TCP sockets still need reset/close/TIME_WAIT polling.
    pub fn tcp_cleanup_pending(&self) -> bool {
        !self.inner.borrow().ownership.orphaned_closing.is_empty()
    }

    /// Whether either protocol's port registry has closed group admission.
    pub fn group_closed(&self) -> bool {
        let inner = self.inner.borrow();
        inner.tcp_ports.is_closed() || inner.udp_ports.is_closed()
    }

    /// Whether the shared TCP port registry has stopped admitting sockets.
    pub fn tcp_group_closed(&self) -> bool {
        self.inner.borrow().tcp_ports.is_closed()
    }

    /// Whether the shared UDP port registry has stopped admitting sockets.
    pub fn udp_group_closed(&self) -> bool {
        self.inner.borrow().udp_ports.is_closed()
    }

    /// Get the first IP address assigned to this reactor's network interface.
    ///
    /// Returns `None` if no IP addresses are configured on the interface.
    pub fn ip_addr(&self) -> Option<smoltcp::wire::IpAddress> {
        let inner = self.inner.borrow();
        inner.iface.ip_addrs().first().map(|cidr| cidr.address())
    }
}
