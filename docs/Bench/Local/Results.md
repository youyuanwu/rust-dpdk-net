# Local benchmark results: DPDK mock rings vs. Tokio loopback

Measured on 2026-12-23 with [ring_bench](../../../dpdk-net-test/examples/ring_bench/).
With eight TCP echo connections, adaptive polling at 64 idle turns delivered
**399k requests/s** versus **404k** for busy polling. With no traffic, the
same two adaptive workers used **0.95% CPU** versus **200%** for busy polling.
Tokio loopback had the highest median TCP bulk throughput, **15.05 Gbit/s**.

## Setup

- Ubuntu 26.04.1 LTS, Linux 7.0.0-1024-azure, Rust 1.100.1, DPDK 25.11.3,
  release build with the workspace's Nehalem CPU target.
- Intel Xeon Platinum 8573C VM, four vCPUs. The guest reports CPUs 0 and 1
  (server workers) as SMT siblings on one core. CPU 2 (client) is on the
  other core. CPU 3 was excluded from the benchmark's affinity mask.
- Eight flows, 1,024-byte echo messages or bulk writes. One outstanding
  request per echo flow. Idle runs have no sockets or traffic.
- Three sequential runs per configuration, each with one second of warmup
  and one second of measurement. Tables show the median of each metric
  across runs, including the median of the three per-run latency percentiles.

CPU is thread CPU time as a percentage of elapsed time, with 100% per fully
busy logical CPU. Notifications count mock RX eventfd writes per second, not
worker wakeups. The number after *Adaptive* is the idle threshold in reactor turns.

## TCP echo

| Mode | Requests/s | p50 (us) | p99 (us) | Server CPU | Client CPU | Notifications/s |
|---|---:|---:|---:|---:|---:|---:|
| DPDK Busy | 403,948 | 18.99 | 32.86 | 199.1% | 100.0% | 0 |
| DPDK Interrupt | 247,069 | 32.35 | 54.02 | 144.2% | 100.0% | 61,352 |
| DPDK Adaptive 64 | 398,771 | 19.52 | 33.15 | 200.0% | 100.0% | 0 |
| DPDK Adaptive 3 | 270,293 | 29.36 | 51.17 | 161.8% | 100.0% | 54,973 |
| Tokio loopback | 157,711 | 48.38 | 76.74 | 123.4% | 100.0% | - |

Raising the threshold from 3 to 64 reduced notifications during short gaps
between requests. Throughput rose 48%, but the workers also spent more CPU
time polling under load.

## UDP echo

| Mode | Requests/s | p50 (us) | p99 (us) | Server CPU | Client CPU | Notifications/s |
|---|---:|---:|---:|---:|---:|---:|
| DPDK Busy | 601,918 | 12.98 | 24.02 | 200.0% | 100.0% | 0 |
| DPDK Interrupt | 385,712 | 18.88 | 37.63 | 169.6% | 100.0% | 75,187 |
| DPDK Adaptive 64 | 585,993 | 13.40 | 24.27 | 200.0% | 100.0% | 0 |
| Tokio loopback | 187,156 | 41.38 | 64.29 | 115.3% | 100.0% | - |

## TCP bulk download and idle CPU

Bulk throughput counts application payload received by the client. The last
column is a separate idle run, not CPU usage during the download.

| Mode | Bulk Gbit/s | Min-max Gbit/s | Bulk server CPU | Bulk client CPU | Idle server CPU |
|---|---:|---:|---:|---:|---:|
| DPDK Busy | 11.65 | 8.05-11.84 | 199.7% | 100.0% | 199.99% |
| DPDK Interrupt | 9.74 | 9.31-10.29 | 185.9% | 100.0% | 0.52% |
| DPDK Adaptive 64 | 11.51 | 10.97-11.86 | 200.0% | 100.0% | 0.95% |
| Tokio loopback | 15.05 | 14.98-15.05 | 200.0% | 80.9% | 0.00% |

These short runs compare complete local software paths. The echo client
used nearly a full CPU in every configuration, so these rates are not server
capacity estimates. The DPDK client also forwards frames between mock ports;
Linux loopback uses kernel sockets. Neither path measures physical NIC performance.

## Reproduce

From the repository root, follow the [local benchmark setup](README.md) and run:

```sh
cargo build --release --locked -j 2 -p dpdk-net-test --example ring_bench
bench() {
    taskset -c 0-2 target/release/examples/ring_bench \
        --queues 2 --connections 8 --payload 1024 --duration 1s "$@"
}
for run in 1 2 3; do
    for protocol in tcp udp tcp-bulk idle; do
        for mode in busy interrupt adaptive; do
            bench --protocol "$protocol" --backend dpdk --poll-mode "$mode"
        done
        bench --protocol "$protocol" --backend tokio
        if [ "$protocol" = tcp ]; then
            bench --protocol tcp --backend dpdk --poll-mode adaptive --idle-poll-threshold 3
        fi
    done
done
```

Each invocation prints a JSON object. Divide `rx_interrupts` by `duration_secs`
before taking the median notification rate. Use `lscpu -e=CPU,CORE,SOCKET`
to check the CPU topology before comparing results on another host.
