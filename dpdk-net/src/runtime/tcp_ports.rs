use super::port_allocator::TcpPortAllocator;
use crate::api::{Errno, Result};
use crate::socket::{ConnectError, ListenError};
use smoltcp::wire::Ipv4Address;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// TCP port ownership shared by reactors on one port/local IPv4 address.
///
/// Outbound ports are exclusive. A listening port can be shared by distinct
/// queues, but cannot overlap an outbound reservation. Raw socket-set users
/// must not bypass these reservations. Closed groups cannot be restarted.
#[derive(Clone)]
pub struct TcpPortRegistry {
    inner: Arc<Shared>,
}

struct Shared {
    domain: Option<(u16, Ipv4Address, u16)>,
    closed: AtomicBool,
    state: Mutex<Reservations>,
}

struct Reservations {
    ports: BTreeMap<u16, Reservation>,
    workers: BTreeSet<u16>,
    allocator: TcpPortAllocator,
}

struct Reservation {
    listening: bool,
    owners: BTreeSet<u16>,
}

pub(crate) struct TcpPortLease {
    registry: TcpPortRegistry,
    pub(crate) port: u16,
    queue: u16,
}

pub(crate) struct TcpWorkerLease(TcpPortRegistry);

impl TcpPortRegistry {
    /// Create a registry for all queues of one port and one local IPv4 address.
    pub fn new(port_id: u16, address: Ipv4Address, queues: u16) -> Result<Self> {
        if queues == 0
            || address.is_unspecified()
            || address.is_multicast()
            || address.is_broadcast()
        {
            return Err(Errno::EINVAL);
        }
        Ok(Self::create(Some((port_id, address, queues))))
    }

    pub(crate) fn standalone() -> Self {
        Self::create(None)
    }

    fn create(domain: Option<(u16, Ipv4Address, u16)>) -> Self {
        Self {
            inner: Arc::new(Shared {
                domain,
                closed: AtomicBool::new(false),
                state: Mutex::new(Reservations {
                    ports: BTreeMap::new(),
                    workers: BTreeSet::new(),
                    allocator: TcpPortAllocator::new(),
                }),
            }),
        }
    }

    /// Stop new allocations across the group. Existing socket leases remain owned.
    pub fn close(&self) {
        let _state = self.inner.state.lock().expect("TCP registry poisoned");
        self.inner.closed.store(true, Ordering::Release);
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    /// Number of reserved ports, including closing sockets and listener leases.
    pub fn reserved_ports(&self) -> usize {
        self.inner
            .state
            .lock()
            .expect("TCP registry poisoned")
            .ports
            .len()
    }

    pub(crate) fn domain(&self) -> Option<(u16, Ipv4Address, u16)> {
        self.inner.domain
    }

    pub(crate) fn attach(&self, port: u16, queue: u16) -> Result<TcpWorkerLease> {
        let Some((expected, _, queues)) = self.domain() else {
            return Err(Errno::EINVAL);
        };
        let mut state = self.inner.state.lock().expect("TCP registry poisoned");
        if port != expected || queue >= queues || self.is_closed() || !state.workers.insert(queue) {
            return Err(Errno::EINVAL);
        }
        Ok(TcpWorkerLease(self.clone()))
    }

    pub(crate) fn listen(
        &self,
        queue: u16,
        port: u16,
    ) -> std::result::Result<Rc<TcpPortLease>, ListenError> {
        let mut state = self.inner.state.lock().expect("TCP registry poisoned");
        if self.is_closed() {
            return Err(ListenError::InvalidState);
        }
        if let Some(reservation) = state.ports.get_mut(&port) {
            if !reservation.listening || !reservation.owners.insert(queue) {
                return Err(ListenError::AddrInUse);
            }
        } else {
            state.ports.insert(
                port,
                Reservation {
                    listening: true,
                    owners: BTreeSet::from([queue]),
                },
            );
        }
        Ok(self.lease(queue, port))
    }

    pub(crate) fn connect(
        &self,
        queue: u16,
        requested: u16,
        occupied: impl IntoIterator<Item = u16>,
        mut eligible: impl FnMut(u16) -> bool,
    ) -> std::result::Result<Rc<TcpPortLease>, ConnectError> {
        let mut state = self.inner.state.lock().expect("TCP registry poisoned");
        if self.is_closed() {
            return Err(ConnectError::Unsupported);
        }
        let port = if requested == 0 {
            let Reservations {
                ports, allocator, ..
            } = &mut *state;
            allocator
                .allocate_matching(ports.keys().copied().chain(occupied), eligible)
                .ok_or(ConnectError::NoEphemeralPorts)?
        } else {
            if state.ports.contains_key(&requested)
                || occupied.into_iter().any(|port| port == requested)
            {
                return Err(ConnectError::AddrInUse);
            }
            if !eligible(requested) {
                return Err(ConnectError::WrongQueue);
            }
            requested
        };
        state.ports.insert(
            port,
            Reservation {
                listening: false,
                owners: BTreeSet::from([queue]),
            },
        );
        Ok(self.lease(queue, port))
    }

    fn lease(&self, queue: u16, port: u16) -> Rc<TcpPortLease> {
        Rc::new(TcpPortLease {
            registry: self.clone(),
            port,
            queue,
        })
    }
}

impl Drop for TcpPortLease {
    fn drop(&mut self) {
        let mut state = self
            .registry
            .inner
            .state
            .lock()
            .expect("TCP registry poisoned");
        let reservation = state
            .ports
            .get_mut(&self.port)
            .expect("TCP lease lost its reservation");
        assert!(reservation.owners.remove(&self.queue));
        if reservation.owners.is_empty() {
            state.ports.remove(&self.port);
        }
    }
}

impl Drop for TcpWorkerLease {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn closed_group_retains_handle_owned_leases_until_drop() {
        let ports = TcpPortRegistry::standalone();
        let first = ports.listen(0, 55000).unwrap();
        let second = ports.listen(1, 55000).unwrap();
        ports.close();
        drop(first);
        assert_eq!(ports.reserved_ports(), 1);
        assert!(matches!(
            ports.connect(0, 0, [], |_| true),
            Err(ConnectError::Unsupported)
        ));
        drop(second);
        assert_eq!(ports.reserved_ports(), 0);
    }

    #[test]
    fn concurrent_workers_reserve_eligible_distinct_ports() {
        let ports = TcpPortRegistry::new(0, Ipv4Address::new(192, 0, 2, 1), 2).unwrap();
        let barrier = Barrier::new(2);
        let assigned = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..2)
                .map(|queue| {
                    let ports = &ports;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let lease = ports
                            .connect(queue, 0, [], |port| port % 2 == queue)
                            .unwrap();
                        barrier.wait();
                        lease.port
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_ne!(assigned[0], assigned[1]);
        assert_eq!(assigned[0] % 2, 0);
        assert_eq!(assigned[1] % 2, 1);
        assert_eq!(ports.reserved_ports(), 0);
    }

    #[test]
    fn listener_leases_exclude_connects_and_duplicate_queue_binds() {
        let ports = TcpPortRegistry::standalone();
        let listener = ports.listen(0, 49152).unwrap();
        let other = ports.listen(1, 49152).unwrap();
        assert!(matches!(
            ports.listen(0, 49152),
            Err(ListenError::AddrInUse)
        ));
        assert!(matches!(
            ports.connect(1, 49152, [], |_| true),
            Err(ConnectError::AddrInUse)
        ));
        let accepted = listener.clone();
        drop(listener);
        drop(other);
        assert!(matches!(
            ports.listen(0, 49152),
            Err(ListenError::AddrInUse)
        ));
        drop(accepted);
        let outbound = ports.connect(1, 49152, [], |_| true).unwrap();
        assert!(matches!(
            ports.listen(0, 49152),
            Err(ListenError::AddrInUse)
        ));
        drop(outbound);
        assert_eq!(ports.reserved_ports(), 0);
    }

    #[test]
    fn exhaustion_wrong_queue_and_closed_groups_leave_no_reservations() {
        let ports = TcpPortRegistry::standalone();
        assert!(matches!(
            ports.connect(0, 0, [], |_| false),
            Err(ConnectError::NoEphemeralPorts)
        ));
        assert!(matches!(
            ports.connect(0, 49152, [], |_| false),
            Err(ConnectError::WrongQueue)
        ));
        let leases: Vec<_> = (49152..=u16::MAX)
            .map(|_| ports.connect(0, 0, [], |_| true).unwrap())
            .collect();
        assert!(matches!(
            ports.connect(1, 0, [], |_| true),
            Err(ConnectError::NoEphemeralPorts)
        ));
        let port = leases.last().unwrap().port;
        drop(leases);
        let lease = ports.connect(1, port, [], |_| true).unwrap();
        ports.close();
        drop(lease);
        assert!(matches!(
            ports.connect(0, 0, [], |_| true),
            Err(ConnectError::Unsupported)
        ));
        assert_eq!(ports.reserved_ports(), 0);
    }
}
