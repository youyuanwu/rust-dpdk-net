# TCP RSS qualification tools

Manual native acceptance tools; these are not currently run by CI.
Both scripts use Python 3's standard library:

- `tcp_echo_peer.py`: Linux kernel TCP echo server on port 8080.
- `verify_tcp_rss.py`: independent Toeplitz/RETA verification of actual RX queues
  in the [Rust qualification client's](../../../dpdk-net-test/examples/tcp_rss_client.rs)
  logs. The Rust client checks the echoed contents.

## Prerequisites

Use two isolated VMs, never management NICs. See the
[VM lab](../../infra-local/README.md) and
[supported RSS profile](../../../docs/Design/TcpActiveOpen.md#native-qualification).
The client example assumes:

| Role | Configuration |
|------|---------------|
| Client | `10.0.1.4/24`, two lcores, hugepages, dedicated data NIC bound for DPDK |
| Peer/gateway | Linux data NIC at `10.0.1.6/24` |
| Routed peer | Additional local address `10.0.2.6/32` on the peer VM |

The qualified backend uses QEMU in-process virtio RSS with `mq`, `rss`, and
`hash` enabled and vhost disabled. Keep RSS settings stable except in the
intentional fault case.

## 1. Build and copy the client

From the repository root, using DPDK headers/libraries matching the client VM:

```bash
cargo build --locked -p dpdk-net-test --example tcp_rss_client
```

Copy `target/debug/examples/tcp_rss_client` to the client VM and
`tests/e2e/tcp-rss/tcp_echo_peer.py` to the peer VM.

## 2. Start the Linux peer

Inside the peer VM, from the directory containing the copied script:

```bash
sudo ip address add 10.0.2.6/32 dev lo
python3 tcp_echo_peer.py 10.0.1.6 10.0.2.6
```

For on-link testing only, omit the additional address and pass just `10.0.1.6`.
Leave the server running during the tests; stop it with Ctrl+C afterward.

## 3. Run the native client

Inside the client VM, with hugepages and its dedicated DPDK data NIC prepared:

```bash
sudo ./tcp_rss_client 0000:00:04.0 10.0.1.6 > onlink.log 2>&1
sudo ./tcp_rss_client 0000:00:04.0 10.0.2.6 > routed.log 2>&1
sudo ./tcp_rss_client 0000:00:04.0 10.0.1.6 fault > fault.log 2>&1
```

Replace the PCI address only with that VM's dedicated data NIC. Run the fault
case last: it deliberately changes RSS and closes the worker group. An expected
failure is logged, but the example exits zero only when its failure gate passes.

For a bundled DPDK runtime, use `sudo env LD_LIBRARY_PATH=/path/to/lib
DPDK_DRIVER_PATH=/path/to/pmd ./tcp_rss_client ...`. The PMD directory must include
virtio and ring-mempool-ops plugins with their unversioned `.so` discovery links.

## 4. Verify the logs

Copy all three logs back to a machine with the checkout. From its repository root:

```bash
python3 tests/e2e/tcp-rss/verify_tcp_rss.py onlink.log
python3 tests/e2e/tcp-rss/verify_tcp_rss.py routed.log --peer 10.0.2.6
python3 tests/e2e/tcp-rss/verify_tcp_rss.py fault.log --fault
```

Normal cases require four distinct clients and FIN delivery per queue, correct
queue placement for every observed packet, and at least 4 MiB of payload per
worker. Fault verification requires traffic on both workers and explicit
changed-RSS rejection. Success prints `Verified native RSS`; a failed check exits
nonzero. Run Python normally, without `-O`, so acceptance assertions remain enabled.
