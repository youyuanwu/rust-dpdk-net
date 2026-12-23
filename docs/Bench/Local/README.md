# Local ring benchmark

Run [ring_bench](../../../dpdk-net-test/examples/ring_bench/) on Linux with
the [test crate's DPDK dependencies](../../../README.md#requirements).
Compare the DPDK mock-ring path (default) with Linux loopback using Tokio.
Neither needs sudo, a physical NIC, hugepages, or changes to host networking.

See [results and reproduction commands](Results.md) for TCP and UDP echo,
TCP bulk transfer, idle CPU, and adaptive threshold comparisons.

## Quick start

From the repository root:

```sh
cargo build --release -j 2 -p dpdk-net-test --example ring_bench
for mode in busy interrupt adaptive; do
    target/release/examples/ring_bench --backend dpdk --protocol tcp --poll-mode "$mode" \
        --queues 2 --connections 64 --payload 1024 --duration 10s
done
target/release/examples/ring_bench --backend tokio --protocol tcp \
    --queues 2 --connections 64 --payload 1024 --duration 10s
```

## Workloads and backends

| `--protocol` | Workload | Metric |
|---|---|---|
| `tcp` (default) | Persistent TCP echo | Completed requests/s and p50/p99 round-trip time |
| `udp` | UDP echo, one source port per flow | Same as TCP echo |
| `tcp-bulk` | Continuous TCP download from the server | Received payload Gbit/s |
| `idle` | No traffic or sockets | Server CPU usage with idle workers |

Both backends pin one server worker to each of the first `--queues` allowed
CPUs (1-8, default 1). Traffic runs require **one additional CPU** for the
single client thread. Use `taskset` before launching to choose the CPU set.

- `--backend dpdk`: `DpdkApp` serves traffic from a smoltcp client that also
  forwards frames between two `net_mock` ports. Server RSS selects the queue.
  `--poll-mode` defaults to `busy`. In `adaptive` mode, each worker arms RX
  interrupts after 64 consecutive idle reactor turns by default. Override
  this with `--poll-mode adaptive --idle-poll-threshold 16`. The threshold
  must be positive and counts turns, not microseconds.
- `--backend tokio`: current-thread Tokio runtimes use Linux sockets on
  `127.0.0.1` and an ephemeral port. `SO_REUSEPORT` distributes flows across
  server workers. This path skips EAL and rejects `--poll-mode`.

Neither distribution guarantees equal load per worker. Both use the same TCP
server handler and leave Nagle enabled. TCP buffering, ACK behavior, and
segmentation can differ between Linux and smoltcp.

Use 1-128 connections (default 8) and 1-1400 payload bytes (default 1024).
Echo keeps one request outstanding per flow and checks replies. Bulk uses the
payload size for server writes, not the TCP segment size. After every flow
receives data, the benchmark warms up for one second, then measures for
`--duration` (default `10s`, also accepts `500ms`). It fails if any flow makes
no progress during measurement. Idle ignores connection and payload settings.

## Interpreting the output

Each run writes one JSON object to stdout. `server_cpu_percent` sums worker
thread CPU time, **100% per fully busy logical CPU**. `client_cpu_percent`
measures the client thread separately, including DPDK software forwarding or
kernel work charged to that thread. These are not whole-system CPU measurements.
`rx_interrupts` counts mock RX eventfd notifications, not runtime wakeups.
`idle_poll_threshold` records the effective adaptive threshold and is `null`
for other modes.
Tokio reports `null` for `poll_mode` and `rx_interrupts`.
`gbps` counts received application payload only (one direction).
Echo latency is in microseconds and excludes requests started during warmup.
Connection setup and shutdown are not timed.

Compare repeated runs with identical CPU placement and workloads. A client
near 100% CPU can limit throughput. Linux loopback can avoid per-frame work
that the mock path performs, including RSS and TX copies. Compare the complete
software paths, not isolated TCP implementations, NIC bandwidth or hardware wake latency.
