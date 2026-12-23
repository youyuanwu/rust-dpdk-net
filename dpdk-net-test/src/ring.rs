//! Ring-backed Ethernet fixtures and packet ownership guards.

use dpdk_net::api::rte::eth::{EthDev, EthDevBuilder, RxQueueConf, TxQueueConf};
use dpdk_net::api::rte::interrupt::ArmResult;
use dpdk_net::api::rte::lcore::Lcore;
use dpdk_net::api::rte::mbuf::Mbuf;
use dpdk_net::api::rte::pktmbuf::MemPool;
use dpdk_net::api::{check_rte_success, rte_errno};
use dpdk_net::runtime::RxSource;
use dpdk_net_sys::ffi;
use nix::errno::Errno;
use nix::sys::eventfd::{EfdFlags, EventFd};
use std::ffi::{CStr, CString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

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

/// Producer side of a simulated one-shot RX interrupt.
pub struct RingSignal {
    fd: EventFd,
    armed: AtomicBool,
}

impl RingSignal {
    /// Publish the packet first. Only the first enqueue after arming signals.
    pub fn notify(&self) -> nix::Result<()> {
        if self.armed.swap(false, Ordering::AcqRel) {
            self.fd.write(1)?;
        }
        Ok(())
    }
}

/// One worker's interrupt handle. Dropping it detaches the RX ring's weak
/// reference, so the port can be reused without keeping the eventfd open.
pub struct RingInterrupt(Arc<RingSignal>);

impl RingInterrupt {
    pub fn pair() -> nix::Result<(Self, Arc<RingSignal>)> {
        let signal = Arc::new(RingSignal {
            fd: EventFd::from_flags(EfdFlags::EFD_NONBLOCK | EfdFlags::EFD_CLOEXEC)?,
            armed: AtomicBool::new(false),
        });
        Ok((Self(signal.clone()), signal))
    }

    /// Pair with the producer's swap before rechecking the RX ring. Packets
    /// published while masked do not cause a retroactive notification.
    pub fn arm(&mut self) -> nix::Result<()> {
        if self.0.armed.swap(true, Ordering::AcqRel) {
            return Err(Errno::EALREADY);
        }
        Ok(())
    }

    /// Mask even on a non-RX wake. A non-semaphore eventfd read drains the
    /// entire counter; zero notifications is normal after a timer wake.
    pub fn finish(&mut self) -> nix::Result<u64> {
        self.0.armed.store(false, Ordering::Release);
        match self.0.fd.read() {
            Err(Errno::EAGAIN) => Ok(0),
            result => result,
        }
    }
}

impl AsFd for RingInterrupt {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.fd.as_fd()
    }
}

impl AsRawFd for RingInterrupt {
    fn as_raw_fd(&self) -> RawFd {
        self.0.fd.as_raw_fd()
    }
}

impl RxSource for RingInterrupt {
    fn arm(&mut self) -> nix::Result<ArmResult> {
        RingInterrupt::arm(self).map(|()| ArmResult::Armed)
    }

    fn finish(&mut self) -> nix::Result<()> {
        RingInterrupt::finish(self).map(|_| ())
    }

    fn close(self) -> nix::Result<()> {
        // The ring holds only a weak reference to this handle's signal.
        Ok(())
    }
}

pub struct PacketRing {
    inner: NonNull<ffi::rte_ring>,
    name: CString,
    pool: Option<Arc<MemPool>>,
    interrupt: Weak<RingSignal>,
}

// These rings use DPDK's default MP/MC synchronization.
unsafe impl Send for PacketRing {}
unsafe impl Sync for PacketRing {}

impl PacketRing {
    fn new(name: &str, size: u32, pool: Option<&Arc<MemPool>>) -> dpdk_net::Result<Self> {
        let name = CString::new(name)?;
        let inner = unsafe { ffi::rte_ring_create(name.as_ptr(), size, -1, 0) };
        Ok(Self {
            inner: NonNull::new(inner).ok_or_else(rte_errno)?,
            name,
            pool: pool.cloned(),
            interrupt: Weak::new(),
        })
    }

    pub fn enqueue(&self, packet: Packet) -> Result<(), Packet> {
        let pool = self.pool.as_ref().expect("Ring has an external pool owner");
        assert!(Arc::ptr_eq(pool, &packet.pool), "Mismatched packet pool");
        let object = packet.mbuf.as_ptr().cast();
        let sent = unsafe {
            ffi::rust_ring_enqueue_burst(self.inner.as_ptr(), &object, 1, std::ptr::null_mut())
        };
        if sent == 1 {
            packet.mbuf.into_raw();
            if let Some(signal) = self.interrupt.upgrade() {
                // Ownership already passed to DPDK; a failed wake cannot
                // return the packet to the caller as a failed enqueue.
                signal.notify().expect("Failed to signal ring RX interrupt");
            }
            Ok(())
        } else {
            Err(packet)
        }
    }

    unsafe fn dequeue_mbuf(&self) -> Option<Mbuf> {
        let mut object = std::ptr::null_mut();
        let received = unsafe {
            ffi::rust_ring_dequeue_burst(self.inner.as_ptr(), &mut object, 1, std::ptr::null_mut())
        };
        if received == 0 {
            return None;
        }
        Some(unsafe { Mbuf::from_raw(object.cast()) }.expect("Packet ring returned a null mbuf"))
    }

    pub fn dequeue(&self) -> Option<Packet> {
        let pool = self.pool.as_ref().expect("Ring has an external pool owner");
        // This ring retains the pool that owns every packet it accepts.
        unsafe { self.dequeue_mbuf() }.map(|mbuf| Packet {
            mbuf,
            pool: pool.clone(),
        })
    }

    /// # Safety
    /// Every possible producer's mempool must remain alive throughout this call.
    /// No externally allocated mbuf escapes: it is copied and freed immediately.
    pub unsafe fn dequeue_bytes(&self) -> Option<Vec<u8>> {
        unsafe { self.dequeue_mbuf() }.map(|mbuf| mbuf.data().to_vec())
    }

    pub fn is_empty(&self) -> bool {
        unsafe { ffi::rust_ring_count(self.inner.as_ptr()) == 0 }
    }
}

impl Drop for PacketRing {
    fn drop(&mut self) {
        if self.pool.is_some() {
            while let Some(packet) = self.dequeue() {
                drop(packet);
            }
        } else if !self.is_empty() {
            eprintln!(
                "External-pool ring {:?} was not drained before teardown",
                self.name
            );
            // Its pool may already be gone. Never dereference these remaining mbufs.
            std::process::exit(1);
        }
        unsafe { ffi::rte_ring_free(self.inner.as_ptr()) };
    }
}

pub struct RingPort {
    pub dev: EthDev,
    pub rx: Vec<PacketRing>,
    pub tx: Vec<PacketRing>,
    device_name: CString,
    queues: u16,
    started: bool,
    closed: bool,
}

impl RingPort {
    pub fn new(
        name: &str,
        queues: u16,
        ring_size: u32,
        rx_pool: &Arc<MemPool>,
        tx_pool: Option<&Arc<MemPool>>,
    ) -> dpdk_net::Result<Self> {
        if queues == 0 {
            return Err("Ring fixture requires at least one queue".into());
        }
        let rx = (0..queues)
            .map(|queue| PacketRing::new(&format!("{name}_rx{queue}"), ring_size, Some(rx_pool)))
            .collect::<dpdk_net::Result<Vec<_>>>()?;
        let tx = (0..queues)
            .map(|queue| PacketRing::new(&format!("{name}_tx{queue}"), ring_size, tx_pool))
            .collect::<dpdk_net::Result<Vec<_>>>()?;
        let rx_ptrs: Vec<_> = rx.iter().map(|ring| ring.inner.as_ptr()).collect();
        let tx_ptrs: Vec<_> = tx.iter().map(|ring| ring.inner.as_ptr()).collect();
        let name = CString::new(name)?;
        let port_id = unsafe {
            ffi::rte_eth_from_rings(
                name.as_ptr(),
                rx_ptrs.as_ptr(),
                u32::from(queues),
                tx_ptrs.as_ptr(),
                u32::from(queues),
                Lcore::main().socket_id(),
            )
        };
        if port_id < 0 {
            return Err(rte_errno().into());
        }
        let dev = EthDev::new(u16::try_from(port_id)?);
        let mut device_name = [0; ffi::RTE_ETH_NAME_MAX_LEN as usize];
        let result = check_rte_success(unsafe {
            ffi::rte_eth_dev_get_name_by_port(dev.port_id(), device_name.as_mut_ptr())
        });
        if let Err(error) = result {
            if let Err(close_error) = dev.close() {
                eprintln!("Failed to close unnamed ring port: {close_error}");
            }
            return Err(error.into());
        }
        Ok(Self {
            dev,
            rx,
            tx,
            device_name: unsafe { CStr::from_ptr(device_name.as_ptr()) }.to_owned(),
            queues,
            started: false,
            closed: false,
        })
    }

    /// Simulate RX interrupts for packets injected through `PacketRing::enqueue`.
    /// Handles are returned in queue order. The net_ring PMD itself is unchanged.
    pub fn enable_rx_interrupts(&mut self) -> dpdk_net::Result<Vec<RingInterrupt>> {
        if self.closed
            || self
                .rx
                .iter()
                .any(|ring| ring.interrupt.strong_count() != 0)
        {
            return Err("Ring port closed or RX interrupts already enabled".into());
        }
        self.rx
            .iter_mut()
            .map(|ring| {
                let (interrupt, signal) = RingInterrupt::pair()?;
                ring.interrupt = Arc::downgrade(&signal);
                Ok(interrupt)
            })
            .collect()
    }

    pub fn start(&mut self, pool: &MemPool) -> dpdk_net::Result<()> {
        self.dev = EthDevBuilder::new(self.dev.port_id())
            .nb_rx_queues(self.queues)
            .nb_tx_queues(self.queues)
            .rx_queue_conf(RxQueueConf::new().nb_desc(128))
            .tx_queue_conf(TxQueueConf::new().nb_desc(128))
            .build(pool)?;
        self.started = true;
        Ok(())
    }

    pub fn close(&mut self) -> dpdk_net::Result<()> {
        if !self.closed {
            if self.started {
                self.dev.stop()?;
            }
            check_rte_success(unsafe { ffi::rte_vdev_uninit(self.device_name.as_ptr()) })?;
            self.closed = true;
        }
        Ok(())
    }
}

impl Drop for RingPort {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            eprintln!("Failed to close ring fixture: {error}");
        }
    }
}
