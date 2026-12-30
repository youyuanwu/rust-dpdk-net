# dpdk-net benchmarks

Use [net-bench](https://github.com/youyuanwu/net-bench) for cross-host
echo and TLS gRPC comparisons. The [KVM HTTP smoke test](../../tests/e2e/README.md#local-kvm-inventory-and-readiness)
checks correctness, not performance.

## Local ring benchmark

Compare DPDK mock rings with Tokio on Linux loopback:

- [Setup, workloads, and metrics](Local/README.md)
- [Results and reproduction commands](Local/Results.md)

## Archived Azure HTTP results

These single-zone tests used the retired [HTTP server](https://github.com/youyuanwu/rust-dpdk-net/tree/a0417b7999845ac3828e7b6cf15cd5c40878a091/tests/dpdk-bench-server)
and [Tokio client](https://github.com/youyuanwu/rust-dpdk-net/tree/a0417b7999845ac3828e7b6cf15cd5c40878a091/tests/dpdk-bench-client)
on Mellanox ConnectX-5 VFs (`mlx5_core`). The server used one thread per
queue. The `Standard_D8s_v5` client limited throughput in the largest test.

- [Standard_D2s_v5](./Azure/BENCHMARK_d2s.md): 2 CPUs, 2 queue pairs.
- [Standard_D4s_v5](./Azure/BENCHMARK_d4s.md): 4 CPUs, 4 queue pairs.
- [Standard_D8s_v5](./Azure/BENCHMARK_d8s.md): 8 CPUs, 8 queue pairs.
