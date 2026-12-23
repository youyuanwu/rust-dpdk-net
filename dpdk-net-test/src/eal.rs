//! Unprivileged EAL initialization for multi-lcore integration tests.

use dpdk_net::api::rte::eal::{Eal, EalBuilder};
use dpdk_net_sys::ffi;
use nix::libc;

pub fn init_eal(name: &str, lcore_count: u16) -> dpdk_net::Result<Eal> {
    if lcore_count == 0 || u32::from(lcore_count) > ffi::RTE_MAX_LCORE / 2 {
        return Err(format!("Unsupported test lcore count: {lcore_count}").into());
    }
    let mut affinity = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
    let result =
        unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&affinity), &mut affinity) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
        .filter(|cpu| unsafe { libc::CPU_ISSET(*cpu, &affinity) })
        .take(usize::from(lcore_count))
        .collect();
    if cpus.len() != usize::from(lcore_count) {
        return Err(format!(
            "Multi-queue ring test requires {lcore_count} CPUs in its allowed affinity set; found {}",
            cpus.len()
        )
        .into());
    }
    let lcores = cpus
        .iter()
        .enumerate()
        .map(|(index, cpu)| format!("{}@{cpu}", 2 * index + 1))
        .collect::<Vec<_>>()
        .join(",");
    // The vdev driver list must be populated before EAL starts probing devices.
    unsafe { crate::mock::register() };
    Ok(EalBuilder::new()
        .no_huge()
        .no_pci()
        .arg("--no-shconf")
        .arg("--no-telemetry")
        .arg(format!("--lcores={lcores}"))
        .file_prefix(name)
        .init()?)
}
