use super::{Rings, driver, rings};
use dpdk_net::api::check_rte_success;
use nix::errno::Errno;
use nix::sys::eventfd::{EfdFlags, EventFd};
use std::ffi::c_int;
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptMode {
    /// EAL reads the eventfd and disable masks the queue.
    Mask,
    /// Disable consumes one external event or returns EAGAIN without disarming.
    Completion,
}

#[derive(Default)]
pub(super) struct Signal {
    armed: AtomicBool,
    notifications: AtomicUsize,
    acknowledgments: AtomicUsize,
    fd: Mutex<Option<EventFd>>,
}

impl Signal {
    fn arm(&self) {
        self.armed.swap(true, Ordering::AcqRel);
    }

    pub(super) fn notifications(&self) -> usize {
        self.notifications.load(Ordering::Relaxed)
    }

    pub(super) fn acknowledgments(&self) -> usize {
        self.acknowledgments.load(Ordering::Relaxed)
    }

    pub(super) fn notify(&self) -> nix::Result<()> {
        // Publish before signaling. No lock or syscall on masked enqueues.
        if self.armed.swap(false, Ordering::AcqRel)
            && let Some(fd) = self.fd.lock().map_err(|_| Errno::EIO)?.as_ref()
        {
            fd.write(1)?;
            self.notifications.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    pub(super) fn mask(&self) {
        self.armed.store(false, Ordering::Release);
    }

    fn acknowledge(&self) -> nix::Result<()> {
        let fd = self.fd.lock().map_err(|_| Errno::EIO)?;
        fd.as_ref().ok_or(Errno::ENOTSUP)?.read()?;
        self.acknowledgments.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

pub(super) unsafe extern "C" fn enable(dev: *mut driver::rte_eth_dev, id: u16) -> c_int {
    if unsafe { (*dev).intr_handle.is_null() } {
        return -nix::libc::ENOTSUP;
    }
    let Some(queue) = unsafe { rings(dev) }.rx.get(usize::from(id)) else {
        return -nix::libc::EINVAL;
    };
    queue.signal.arm();
    0
}

#[test]
fn notifications_coalesce_until_rearmed() -> nix::Result<()> {
    let signal = Signal::default();
    let fd = EventFd::from_flags(EfdFlags::EFD_NONBLOCK | EfdFlags::EFD_CLOEXEC)?;
    *signal.fd.lock().unwrap() = Some(fd);
    for _ in 0..2 {
        signal.arm();
        signal.notify()?;
        signal.notify()?;
        assert_eq!(signal.fd.lock().unwrap().as_ref().unwrap().read()?, 1);
    }
    Ok(())
}

pub(super) unsafe extern "C" fn disable(dev: *mut driver::rte_eth_dev, id: u16) -> c_int {
    let rings = unsafe { rings(dev) };
    let Some(queue) = rings.rx.get(usize::from(id)) else {
        return -nix::libc::EINVAL;
    };
    match rings.interrupt_mode {
        InterruptMode::Mask => queue.signal.mask(),
        InterruptMode::Completion => {
            if let Err(error) = queue.signal.acknowledge() {
                return -(error as c_int);
            }
        }
    }
    0
}

struct Vectors(*mut driver::rte_intr_handle);

impl Drop for Vectors {
    fn drop(&mut self) {
        unsafe {
            driver::rte_intr_vec_list_free(self.0);
            driver::rte_intr_instance_free(self.0);
        }
    }
}

pub(super) unsafe fn configure(
    dev: *mut driver::rte_eth_dev,
    rings: &Rings,
    data: &driver::rte_eth_dev_data,
) -> nix::Result<()> {
    if data.dev_conf.intr_conf.rxq() == 0 {
        unsafe { release(dev, rings) };
        return Ok(());
    }
    let count = i32::from(data.nb_rx_queues);
    // RTE_INTR_INSTANCE_F_PRIVATE is UINT32_C(0), not emitted by bindgen.
    let handle = unsafe { driver::rte_intr_instance_alloc(0) };
    if handle.is_null() {
        return Err(Errno::ENOMEM);
    }
    let vectors = Vectors(handle);
    let mut fds = Vec::with_capacity(count as usize);
    let (kind, flags) = match rings.interrupt_mode {
        InterruptMode::Mask => (
            driver::rte_intr_handle_type_RTE_INTR_HANDLE_VDEV,
            EfdFlags::empty(),
        ),
        InterruptMode::Completion => (
            driver::rte_intr_handle_type_RTE_INTR_HANDLE_EXT,
            EfdFlags::EFD_SEMAPHORE,
        ),
    };
    unsafe {
        check_rte_success(driver::rte_intr_type_set(handle, kind))?;
        check_rte_success(driver::rte_intr_efd_counter_size_set(handle, 8))?;
        check_rte_success(driver::rte_intr_nb_efd_set(handle, count))?;
        check_rte_success(driver::rte_intr_max_intr_set(handle, count))?;
        check_rte_success(driver::rte_intr_vec_list_alloc(
            handle,
            c"net_mock".as_ptr(),
            count,
        ))?;
        for id in 0..count {
            let fd = EventFd::from_flags(EfdFlags::EFD_NONBLOCK | EfdFlags::EFD_CLOEXEC | flags)?;
            check_rte_success(driver::rte_intr_efds_index_set(handle, id, fd.as_raw_fd()))?;
            let vector = id + driver::RTE_INTR_VEC_RXTX_OFFSET as i32;
            check_rte_success(driver::rte_intr_vec_list_index_set(handle, id, vector))?;
            fds.push(fd);
        }
        release(dev, rings);
        for (queue, fd) in rings.rx.iter().zip(fds) {
            *queue.signal.fd.lock().unwrap_or_else(|e| e.into_inner()) = Some(fd);
        }
        (*dev).intr_handle = vectors.0;
        std::mem::forget(vectors);
    }
    Ok(())
}

pub(super) unsafe fn release(dev: *mut driver::rte_eth_dev, rings: &Rings) {
    let handle = unsafe { ptr::replace(&mut (*dev).intr_handle, ptr::null_mut()) };
    if !handle.is_null() {
        drop(Vectors(handle));
        for queue in &rings.rx {
            queue.signal.mask();
            queue
                .signal
                .fd
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
        }
    }
}
