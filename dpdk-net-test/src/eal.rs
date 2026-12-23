//! Unprivileged EAL initialization for multi-lcore integration tests.

use dpdk_net::api::rte::eal::{Eal, EalBuilder};
use dpdk_net_sys::ffi;
use nix::sched::{CpuSet, sched_getaffinity};
use nix::unistd::Pid;

/// In EAL assignment order. Query before EAL pins the main thread.
pub fn allowed_cpus() -> nix::Result<Vec<usize>> {
    let affinity = sched_getaffinity(Pid::from_raw(0))?;
    let mut cpus = Vec::new();
    for cpu in 0..CpuSet::count() {
        if affinity.is_set(cpu)? {
            cpus.push(cpu);
        }
    }
    Ok(cpus)
}

pub fn init_eal(name: &str, lcore_count: u16) -> dpdk_net::Result<Eal> {
    if lcore_count == 0 || u32::from(lcore_count) > ffi::RTE_MAX_LCORE / 2 {
        return Err(format!("Unsupported test lcore count: {lcore_count}").into());
    }
    let mut cpus = allowed_cpus()?;
    cpus.truncate(usize::from(lcore_count));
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
