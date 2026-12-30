use super::port_allocator::PortAllocator;
use crate::api::{Errno, Result};
use crate::socket::{ConnectError, ListenError};
use atomic_waker::AtomicWaker;
use smoltcp::wire::Ipv4Address;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

/// Protocol-specific port ownership shared by reactors on one port/local address.
///
/// Outbound ports are exclusive. A listening port can be shared by distinct
/// queues, but cannot overlap an outbound reservation. Raw socket-set users
/// must not bypass these reservations. Closed groups cannot be restarted.
#[derive(Clone)]
pub struct PortRegistry<const PROTOCOL: u8> {
    inner: Arc<Shared>,
}

/// TCP port reservations shared by reactors in one worker group.
pub type TcpPortRegistry = PortRegistry<6>;
/// UDP port reservations, independent of the group's TCP ports.
pub type UdpPortRegistry = PortRegistry<17>;
pub(crate) type TcpPortLease = PortLease<6>;
pub(crate) type UdpPortLease = PortLease<17>;
pub(crate) type TcpWorkerLease = WorkerLease<6>;
pub(crate) type UdpWorkerLease = WorkerLease<17>;

struct Shared {
    domain: Option<(u16, Ipv4Address, u16)>,
    closed: AtomicBool,
    state: Mutex<Reservations>,
}

struct Reservations {
    ports: BTreeMap<u16, Reservation>,
    workers: BTreeMap<u16, Arc<AtomicWaker>>,
    allocator: PortAllocator,
}

struct Reservation {
    listening: bool,
    owners: BTreeSet<u16>,
}

pub(crate) struct PortLease<const PROTOCOL: u8> {
    registry: PortRegistry<PROTOCOL>,
    pub(crate) port: u16,
    queue: u16,
}

/// A queue's membership in a shared port registry. Losing one owner closes
/// admission for all peers because RSS may still steer replies to that queue.
pub(crate) struct WorkerLease<const PROTOCOL: u8> {
    registry: PortRegistry<PROTOCOL>,
    closed: Arc<AtomicWaker>,
}

impl<const PROTOCOL: u8> PortRegistry<PROTOCOL> {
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
                    workers: BTreeMap::new(),
                    allocator: PortAllocator::new(),
                }),
            }),
        }
    }

    /// Stop new allocations across the group. Existing socket leases remain owned.
    pub fn close(&self) {
        let mut state = self.inner.state.lock().expect("Port registry poisoned");
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let workers = std::mem::take(&mut state.workers);
        // A woken worker may immediately try to release its port reservations.
        drop(state);
        for closed in workers.into_values() {
            closed.wake();
        }
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    /// Number of reserved ports, including closing sockets and listener leases.
    pub fn reserved_ports(&self) -> usize {
        self.inner
            .state
            .lock()
            .expect("Port registry poisoned")
            .ports
            .len()
    }

    pub(crate) fn domain(&self) -> Option<(u16, Ipv4Address, u16)> {
        self.inner.domain
    }

    pub(crate) fn attach(&self, port: u16, queue: u16) -> Result<WorkerLease<PROTOCOL>> {
        let Some((expected, _, queues)) = self.domain() else {
            return Err(Errno::EINVAL);
        };
        let mut state = self.inner.state.lock().expect("Port registry poisoned");
        if port != expected
            || queue >= queues
            || self.is_closed()
            || state.workers.contains_key(&queue)
        {
            return Err(Errno::EINVAL);
        }
        let closed = Arc::new(AtomicWaker::new());
        state.workers.insert(queue, closed.clone());
        Ok(WorkerLease {
            registry: self.clone(),
            closed,
        })
    }

    pub(crate) fn listen(
        &self,
        queue: u16,
        port: u16,
    ) -> std::result::Result<Rc<PortLease<PROTOCOL>>, ListenError> {
        let mut state = self.inner.state.lock().expect("Port registry poisoned");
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
    ) -> std::result::Result<Rc<PortLease<PROTOCOL>>, ConnectError> {
        let mut state = self.inner.state.lock().expect("Port registry poisoned");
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

    fn lease(&self, queue: u16, port: u16) -> Rc<PortLease<PROTOCOL>> {
        Rc::new(PortLease {
            registry: self.clone(),
            port,
            queue,
        })
    }
}

impl<const PROTOCOL: u8> Drop for PortLease<PROTOCOL> {
    fn drop(&mut self) {
        let mut state = self
            .registry
            .inner
            .state
            .lock()
            .expect("Port registry poisoned");
        let reservation = state
            .ports
            .get_mut(&self.port)
            .expect("Port lease lost its reservation");
        assert!(reservation.owners.remove(&self.queue));
        if reservation.owners.is_empty() {
            state.ports.remove(&self.port);
        }
    }
}

impl<const PROTOCOL: u8> WorkerLease<PROTOCOL> {
    pub(crate) fn poll_closed(&self, cx: &mut Context<'_>) -> Poll<()> {
        self.closed.register(cx.waker());
        if self.registry.is_closed() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl<const PROTOCOL: u8> Drop for WorkerLease<PROTOCOL> {
    fn drop(&mut self) {
        self.registry.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::task::Waker;

    #[test]
    fn losing_a_worker_wakes_existing_and_late_subscribers() {
        struct Counter(std::sync::atomic::AtomicUsize);
        impl std::task::Wake for Counter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let ports = TcpPortRegistry::new(0, Ipv4Address::new(192, 0, 2, 1), 3).unwrap();
        let owner = ports.attach(0, 0).unwrap();
        let peer = ports.attach(0, 1).unwrap();
        let late = ports.attach(0, 2).unwrap();
        let counter = Arc::new(Counter(0.into()));
        let waker = Waker::from(counter.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(peer.poll_closed(&mut cx).is_pending());
        drop(owner);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        ports.close();
        assert!(peer.poll_closed(&mut cx).is_ready());
        assert!(late.poll_closed(&mut cx).is_ready());
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn udp_reservations_exclude_services_but_not_tcp_and_release_immediately() {
        let udp = UdpPortRegistry::new(0, Ipv4Address::new(192, 0, 2, 1), 2).unwrap();
        let tcp = TcpPortRegistry::new(0, Ipv4Address::new(192, 0, 2, 1), 2).unwrap();
        let service = udp.listen(0, 49152).unwrap();
        let client = udp.connect(1, 0, [], |_| true).unwrap();
        assert_eq!(client.port, 49153);
        assert!(matches!(
            udp.listen(0, client.port),
            Err(ListenError::AddrInUse)
        ));
        let same_tcp_port = tcp.connect(0, client.port, [], |_| true).unwrap();
        drop(client);
        drop(udp.connect(0, 49153, [], |_| true).unwrap());
        drop((service, same_tcp_port));
        assert_eq!(udp.reserved_ports(), 0);
    }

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
