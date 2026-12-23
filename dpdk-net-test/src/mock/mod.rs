//! Ring-backed virtual Ethernet driver for unprivileged integration tests.

mod interrupt;
mod ring;
mod rss;

use dpdk_net::api::rte::eth::{EthConf, EthDev, EthDevBuilder, RxQueueConf, TxQueueConf};
use dpdk_net::api::rte::pktmbuf::MemPool;
use dpdk_net_sys::ffi;
pub use interrupt::InterruptMode;
use nix::libc;
pub use ring::{Packet, PacketRing};
use std::cell::Cell;
use std::ffi::{CString, c_int};
use std::ptr;
use std::sync::{Arc, Once, RwLock};

#[allow(
    dead_code,
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    clippy::all
)]
mod driver {
    use dpdk_net_sys::ffi::{rte_eth_dev_info, rte_mbuf, rte_mempool};
    include!(concat!(env!("OUT_DIR"), "/mock_bindings.rs"));
}

// The ops table contains only nullable function pointers. Unsupported operations
// must be NULL so ethdev can report ENOTSUP.
static OPS: driver::eth_dev_ops = driver::eth_dev_ops {
    dev_infos_get: Some(info),
    dev_configure: Some(configure),
    dev_start: Some(start),
    dev_stop: Some(stop),
    dev_close: Some(close),
    link_update: Some(link_update),
    rx_queue_setup: Some(ring::rx_setup),
    tx_queue_setup: Some(ring::tx_setup),
    rx_queue_intr_enable: Some(interrupt::enable),
    rx_queue_intr_disable: Some(interrupt::disable),
    rss_hash_update: Some(rss::update),
    rss_hash_conf_get: Some(rss::query),
    reta_update: Some(rss::reta_update),
    reta_query: Some(rss::reta_query),
    ..unsafe { std::mem::zeroed() }
};

pub struct Rings {
    pub rx: Vec<PacketRing>,
    pub tx: Vec<PacketRing>,
    interrupt_mode: InterruptMode,
    rss: RwLock<rss::Rss>,
}

// rte_vdev_init probes synchronously on the caller. Transfer an Arc without
// encoding Rust pointers in device arguments or keeping a global port registry.
thread_local! {
    static PROBING: Cell<Option<Arc<Rings>>> = const { Cell::new(None) };
}

// Only valid inside a callback on a live device. The PMD's Arc is released by close.
unsafe fn rings<'a>(dev: *mut driver::rte_eth_dev) -> &'a Rings {
    unsafe { &*(*dev).process_private.cast::<Rings>() }
}

unsafe extern "C" fn info(dev: *mut driver::rte_eth_dev, out: *mut ffi::rte_eth_dev_info) -> c_int {
    unsafe {
        let queues = rings(dev).rx.len() as u16;
        (*out).max_rx_queues = queues;
        (*out).max_tx_queues = queues;
        (*out).max_mac_addrs = 1;
        (*out).max_rx_pktlen = 1518;
        (*out).max_mtu = 1500;
        if queues > 1 {
            (*out).reta_size = rss::RETA_SIZE;
            (*out).hash_key_size = 40;
            (*out).flow_type_rss_offloads = rss::SUPPORTED;
        }
    }
    0
}

unsafe extern "C" fn probe(vdev: *mut driver::rte_vdev_device) -> c_int {
    let Some(rings) = PROBING.take() else {
        return -libc::EINVAL;
    };
    let dev = unsafe { driver::rte_eth_vdev_allocate(vdev, size_of::<driver::rte_ether_addr>()) };
    if dev.is_null() {
        return -libc::ENOSPC;
    }
    unsafe {
        let data = &mut *(*dev).data;
        data.mac_addrs = data.dev_private.cast();
        let [hi, lo] = data.port_id.to_be_bytes();
        (*data.mac_addrs).addr_bytes = [2, 0, 0, 1, hi, lo];
        (*dev).process_private = Arc::into_raw(rings).cast_mut().cast();
        (*dev).rx_pkt_burst = Some(ring::rx_burst);
        (*dev).tx_pkt_burst = Some(ring::tx_burst);
        (*dev).dev_ops = &OPS;
        driver::rte_eth_dev_probing_finish(dev);
    }
    0
}

unsafe extern "C" fn configure(dev: *mut driver::rte_eth_dev) -> c_int {
    let data = unsafe { &*(*dev).data };
    let rings = unsafe { rings(dev) };
    let Ok(mut current) = rings.rss.write() else {
        return -libc::EIO;
    };
    let next = match unsafe { rss::configure(data) } {
        Ok(rss) => rss,
        Err(err) => return -(err as c_int),
    };
    if let Err(err) = unsafe { interrupt::configure(dev, rings, data) } {
        return -(err as c_int);
    }
    *current = next;
    0
}

unsafe extern "C" fn start(dev: *mut driver::rte_eth_dev) -> c_int {
    let data = unsafe { &mut *(*dev).data };
    for (slots, count) in [
        (data.rx_queues, data.nb_rx_queues),
        (data.tx_queues, data.nb_tx_queues),
    ] {
        if (0..count).any(|i| unsafe { (*slots.add(usize::from(i))).is_null() }) {
            return -libc::EINVAL;
        }
    }
    data.rx_queue_state[..usize::from(data.nb_rx_queues)]
        .fill(driver::RTE_ETH_QUEUE_STATE_STARTED as u8);
    data.tx_queue_state[..usize::from(data.nb_tx_queues)]
        .fill(driver::RTE_ETH_QUEUE_STATE_STARTED as u8);
    unsafe {
        data.dev_link
            .__bindgen_anon_1
            .__bindgen_anon_1
            .set_link_status(1)
    };
    0
}

unsafe extern "C" fn stop(dev: *mut driver::rte_eth_dev) -> c_int {
    let data = unsafe { &mut *(*dev).data };
    unsafe {
        data.dev_link
            .__bindgen_anon_1
            .__bindgen_anon_1
            .set_link_status(0)
    };
    data.rx_queue_state
        .fill(driver::RTE_ETH_QUEUE_STATE_STOPPED as u8);
    data.tx_queue_state
        .fill(driver::RTE_ETH_QUEUE_STATE_STOPPED as u8);
    let rings = unsafe { rings(dev) };
    for queue in &rings.rx {
        queue.signal.mask();
    }
    0
}

unsafe extern "C" fn link_update(_: *mut driver::rte_eth_dev, _: c_int) -> c_int {
    0
}

unsafe extern "C" fn close(dev: *mut driver::rte_eth_dev) -> c_int {
    unsafe {
        // ethdev frees dev_private and mac_addrs separately. They alias here.
        (*(*dev).data).mac_addrs = ptr::null_mut();
        let state = ptr::replace(&mut (*dev).process_private, ptr::null_mut());
        if !state.is_null() {
            let rings = Arc::from_raw(state.cast::<Rings>());
            interrupt::release(dev, &rings);
        }
    }
    0
}

unsafe extern "C" fn remove(vdev: *mut driver::rte_vdev_device) -> c_int {
    let name = unsafe { driver::rte_vdev_device_name(vdev) };
    let dev = unsafe { driver::rte_eth_dev_allocated(name) };
    if dev.is_null() {
        return 0; // Already closed through ethdev.
    }
    unsafe {
        close(dev);
        driver::rte_eth_dev_release_port(dev)
    }
}

/// Register the virtual driver before initializing EAL, like RTE_PMD_REGISTER_VDEV.
///
/// # Safety
/// DPDK's driver list is unsynchronized. Do not race registration with EAL
/// initialization, device probing, or any other driver list access.
pub(crate) unsafe fn register() {
    static REGISTER: Once = Once::new();
    // The vdev bus links this descriptor into its intrusive list for process life.
    static mut DRIVER: driver::rte_vdev_driver = driver::rte_vdev_driver {
        driver: driver::rte_driver {
            name: c"net_mock".as_ptr(),
            ..unsafe { std::mem::zeroed() }
        },
        probe: Some(probe),
        remove: Some(remove),
        ..unsafe { std::mem::zeroed() }
    };
    REGISTER.call_once(|| unsafe { driver::rte_vdev_register(&raw mut DRIVER) });
}

/// The fixture controls the virtual bus device. Either it or DpdkApp can own
/// the started ethdev, while peers retain access to the packet rings.
pub struct RingPort {
    pub dev: EthDev,
    name: CString,
    rings: Arc<Rings>,
    started: bool,
    closed: bool,
}

impl std::ops::Deref for RingPort {
    type Target = Rings;

    fn deref(&self) -> &Rings {
        &self.rings
    }
}

impl RingPort {
    pub fn new(
        name: &str,
        queues: u16,
        size: u32,
        rx_pool: &Arc<MemPool>,
        tx_pool: Option<&Arc<MemPool>>,
    ) -> dpdk_net::Result<Self> {
        Self::new_with_interrupt_mode(name, queues, size, rx_pool, tx_pool, InterruptMode::Mask)
    }

    /// Select how the mock PMD acknowledges RX if the application enables interrupts.
    pub fn new_with_interrupt_mode(
        name: &str,
        queues: u16,
        size: u32,
        rx_pool: &Arc<MemPool>,
        tx_pool: Option<&Arc<MemPool>>,
        interrupt_mode: InterruptMode,
    ) -> dpdk_net::Result<Self> {
        if queues == 0 || queues > rss::RETA_SIZE {
            return Err(format!("Expected 1..={} mock queues", rss::RETA_SIZE).into());
        }
        let make = |direction: &str, pool: &Arc<MemPool>| {
            (0..queues)
                .map(|q| PacketRing::new(&format!("{name}_{direction}{q}"), size, pool))
                .collect::<dpdk_net::Result<Vec<_>>>()
        };
        let rings = Arc::new(Rings {
            rx: make("rx", rx_pool)?,
            tx: make("tx", tx_pool.unwrap_or(rx_pool))?,
            interrupt_mode,
            rss: RwLock::default(),
        });
        let name = CString::new(format!("net_mock_{name}"))?;
        PROBING.set(Some(rings.clone()));
        let ret = unsafe { driver::rte_vdev_init(name.as_ptr(), std::ptr::null()) };
        PROBING.set(None);
        if ret != 0 {
            return Err(format!("Cannot create {name:?}: rte_vdev_init returned {ret}").into());
        }
        let mut port = 0;
        let ret = unsafe { driver::rte_eth_dev_get_port_by_name(name.as_ptr(), &mut port) };
        if ret != 0 {
            let cleanup = unsafe { ffi::rte_vdev_uninit(name.as_ptr()) };
            return Err(format!("Cannot find {name:?}: {ret}, uninit returned {cleanup}").into());
        }
        Ok(Self {
            dev: EthDev::new(port),
            name,
            rings,
            started: false,
            closed: false,
        })
    }

    pub fn start(&mut self, pool: &MemPool) -> dpdk_net::Result<()> {
        self.start_queues(pool, false)
    }

    pub fn start_with_interrupts(&mut self, pool: &MemPool) -> dpdk_net::Result<()> {
        self.start_queues(pool, true)
    }

    // DpdkApp or a failed builder can release the ethdev before the fixture
    // removes its vdev. A numeric port ID alone can then name another device.
    fn owns_ethdev(&self) -> bool {
        let mut id = 0;
        !self.closed
            && unsafe { driver::rte_eth_dev_get_port_by_name(self.name.as_ptr(), &mut id) } == 0
            && id == self.dev.port_id()
    }

    fn start_queues(&mut self, pool: &MemPool, interrupts: bool) -> dpdk_net::Result<()> {
        if !self.owns_ethdev() {
            return Err(format!("Mock ethdev {:?} has been released", self.name).into());
        }
        let queues = self.rx.len() as u16;
        let mut builder = EthDevBuilder::new(self.dev.port_id())
            .nb_rx_queues(queues)
            .nb_tx_queues(queues)
            .rx_queue_conf(RxQueueConf::new().nb_desc(128))
            .tx_queue_conf(TxQueueConf::new().nb_desc(128));
        if queues > 1 {
            builder = builder
                .eth_conf(EthConf::new().rss_with_hash(rss::SUPPORTED))
                .strict_rss();
        }
        if interrupts {
            builder = builder.rx_interrupts();
        }
        self.dev = builder.build(pool)?;
        self.started = true;
        Ok(())
    }

    /// Deliver a frame using the PMD's current RSS configuration.
    pub fn inject(&self, packet: Packet) -> Result<u16, Packet> {
        let queue = self
            .rss
            .read()
            .expect("Mock RSS lock poisoned")
            .queue(packet.mbuf.data());
        self.rx[usize::from(queue)].enqueue(packet)?;
        Ok(queue)
    }

    pub fn close(&mut self) -> dpdk_net::Result<()> {
        if !self.closed {
            if self.started && self.owns_ethdev() {
                self.dev.stop()?;
                self.started = false;
            }
            let ret = unsafe { ffi::rte_vdev_uninit(self.name.as_ptr()) };
            if ret != 0 {
                return Err(format!("Cannot remove {:?}: {ret}", self.name).into());
            }
            self.closed = true;
        }
        Ok(())
    }
}

impl Drop for RingPort {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            eprintln!("Failed to close mock port: {error}");
        }
    }
}
