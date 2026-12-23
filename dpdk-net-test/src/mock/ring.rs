use super::{driver, interrupt::Signal, rings};
use dpdk_net::api::rte::mbuf::Mbuf;
use dpdk_net::api::rte::pktmbuf::MemPool;
use dpdk_net::api::rte_errno;
use dpdk_net_sys::ffi;
use std::ffi::{CString, c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::Arc;

pub struct Packet {
    pub mbuf: Mbuf,
    pool: Arc<MemPool>,
}

impl Packet {
    pub fn new(pool: &Arc<MemPool>, data: &[u8]) -> dpdk_net::Result<Self> {
        let mut mbuf = pool.try_alloc().ok_or("Test mempool exhausted")?;
        if !mbuf.copy_from_slice(data) {
            return Err("Test payload exceeds mbuf capacity".into());
        }
        Ok(Self {
            mbuf,
            pool: pool.clone(),
        })
    }
}

pub struct PacketRing {
    inner: NonNull<ffi::rte_ring>,
    pool: Arc<MemPool>,
    pub(super) signal: Signal,
}

// These rings use DPDK's default MP/MC synchronization.
unsafe impl Send for PacketRing {}
unsafe impl Sync for PacketRing {}

impl PacketRing {
    pub(super) fn new(name: &str, size: u32, pool: &Arc<MemPool>) -> dpdk_net::Result<Self> {
        let name = CString::new(name)?;
        let inner = unsafe { ffi::rte_ring_create(name.as_ptr(), size, -1, 0) };
        Ok(Self {
            inner: NonNull::new(inner).ok_or_else(rte_errno)?,
            pool: pool.clone(),
            signal: Signal::default(),
        })
    }

    /// Inject on this exact queue, bypassing RSS. Only published RX packets can wake a worker.
    pub fn enqueue(&self, packet: Packet) -> Result<(), Packet> {
        assert!(
            Arc::ptr_eq(&self.pool, &packet.pool),
            "Mismatched packet pool"
        );
        if !self.push(packet.mbuf.as_ptr()) {
            return Err(packet);
        }
        packet.mbuf.into_raw();
        self.signal
            .notify()
            .expect("Failed to signal ring RX interrupt");
        Ok(())
    }

    fn push(&self, mbuf: *mut ffi::rte_mbuf) -> bool {
        unsafe {
            ffi::rust_ring_enqueue_burst(self.inner.as_ptr(), &mbuf.cast(), 1, ptr::null_mut()) == 1
        }
    }

    pub fn dequeue(&self) -> Option<Packet> {
        let mut object = ptr::null_mut();
        let received = unsafe {
            ffi::rust_ring_dequeue_burst(self.inner.as_ptr(), &mut object, 1, ptr::null_mut())
        };
        if received == 0 {
            return None;
        }
        let mbuf =
            unsafe { Mbuf::from_raw(object.cast()) }.expect("Packet ring returned a null mbuf");
        Some(Packet {
            mbuf,
            pool: self.pool.clone(),
        })
    }

    pub fn is_empty(&self) -> bool {
        unsafe { ffi::rust_ring_count(self.inner.as_ptr()) == 0 }
    }

    /// Successful eventfd writes over this ring's lifetime, including before port close.
    pub fn rx_interrupt_count(&self) -> usize {
        self.signal.notifications()
    }

    /// Completions consumed by the PMD, excluding empty reads and EAL dispatch.
    pub fn rx_completion_ack_count(&self) -> usize {
        self.signal.acknowledgments()
    }
}

impl Drop for PacketRing {
    fn drop(&mut self) {
        while self.dequeue().is_some() {}
        unsafe { ffi::rte_ring_free(self.inner.as_ptr()) };
    }
}

// The PMD retains the immutable ring arrays through close. DPDK borrows their
// elements as queue contexts; no queue-specific allocation or release is needed.
unsafe fn setup(queues: &[PacketRing], slots: *mut *mut c_void, id: u16) -> c_int {
    let Some(queue) = queues.get(usize::from(id)) else {
        return -nix::libc::EINVAL;
    };
    unsafe { *slots.add(usize::from(id)) = ptr::from_ref(queue).cast_mut().cast() };
    0
}

pub(super) unsafe extern "C" fn rx_setup(
    dev: *mut driver::rte_eth_dev,
    id: u16,
    _: u16,
    _: u32,
    _: *const driver::rte_eth_rxconf,
    _: *mut ffi::rte_mempool,
) -> c_int {
    unsafe { setup(&rings(dev).rx, (*(*dev).data).rx_queues, id) }
}

pub(super) unsafe extern "C" fn tx_setup(
    dev: *mut driver::rte_eth_dev,
    id: u16,
    _: u16,
    _: u32,
    _: *const driver::rte_eth_txconf,
) -> c_int {
    unsafe { setup(&rings(dev).tx, (*(*dev).data).tx_queues, id) }
}

pub(super) unsafe extern "C" fn rx_burst(
    queue: *mut c_void,
    packets: *mut *mut ffi::rte_mbuf,
    count: u16,
) -> u16 {
    let ring = unsafe { &*queue.cast::<PacketRing>() };
    unsafe {
        ffi::rust_ring_dequeue_burst(
            ring.inner.as_ptr(),
            packets.cast(),
            count.into(),
            ptr::null_mut(),
        ) as u16
    }
}

pub(super) unsafe extern "C" fn tx_burst(
    queue: *mut c_void,
    packets: *mut *mut ffi::rte_mbuf,
    count: u16,
) -> u16 {
    let ring = unsafe { &*queue.cast::<PacketRing>() };
    for index in 0..count {
        let mbuf = unsafe { *packets.add(usize::from(index)) };
        if unsafe { (*mbuf).pool } == ring.pool.as_ptr() {
            if !ring.push(mbuf) {
                return index;
            }
        } else {
            // DpdkApp can destroy its own pool before the test peer drains TX.
            // Only consume the original once a fixture-owned copy is published.
            let copy = unsafe { driver::rte_pktmbuf_copy(mbuf, ring.pool.as_ptr(), 0, u32::MAX) };
            if copy.is_null() {
                return index;
            }
            if !ring.push(copy) {
                unsafe { ffi::rust_pktmbuf_free(copy) };
                return index;
            }
            unsafe { ffi::rust_pktmbuf_free(mbuf) };
        }
    }
    count
}
