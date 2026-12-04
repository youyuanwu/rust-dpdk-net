//! Unprivileged EAL initialization for two-lcore integration tests.

use dpdk_net::api::rte::eal::{Eal, EalBuilder};
use nix::libc;

pub fn init_eal(name: &str) -> dpdk_net::Result<Eal> {
    let mut affinity = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
    let result =
        unsafe { libc::sched_getaffinity(0, std::mem::size_of_val(&affinity), &mut affinity) };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let cpus: Vec<_> = (0..libc::CPU_SETSIZE as usize)
        .filter(|cpu| unsafe { libc::CPU_ISSET(*cpu, &affinity) })
        .take(2)
        .collect();
    let [first, second] = cpus.as_slice() else {
        return Err("Multi-queue ring test requires two CPUs in its allowed affinity set".into());
    };
    Ok(EalBuilder::new()
        .no_huge()
        .no_pci()
        .arg("--no-shconf")
        .arg("--no-telemetry")
        .arg(format!("--lcores=1@{first},3@{second}"))
        .file_prefix(name)
        .init()?)
}
