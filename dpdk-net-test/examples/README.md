# DPDK TCP Server Example

This example demonstrates a TCP echo server running on DPDK with smoltcp.

For a local benchmark without a physical NIC or root, see
[ring_bench](../../docs/Bench/Local/README.md).

## Multi-queue client qualification

`tcp_rss_client` exercises eight outbound clients against an isolated Linux
echo peer, with actual RX-queue tracing and a changed-RSS failure case.
See [the qualification procedure](../../docs/Design/TcpActiveOpen.md#native-qualification).
Never select a management NIC.

`udp_rss_client` exercises eight fixed-peer UDP clients, exact empty/odd/full-size
datagrams, and changed-RSS rejection. On-link and routed qualification use a
separate Linux UDP peer and independently verify actual RX queues.
See [the TCP/UDP tool instructions](../../tests/e2e/tcp-rss/README.md).

## What it does

- Uses the dedicated `eth1` data interface (`10.0.0.5` in this example)
- Starts a TCP server listening on port 8080
- Echoes back any data received from clients
- Uses smoltcp for the TCP/IP stack

## Prerequisites

- Hugepages configured (automatically done by the example)
- eth1 interface available and configured
- Root/sudo access for DPDK

## Running the server

```bash
cargo run --example dpdk_tcp_server
```

## Testing from a client

From another machine on the same network (10.0.0.0/24):

```bash
# Using netcat
nc 10.0.0.5 8080

# Using telnet
telnet 10.0.0.5 8080

# Using Python
python3 -c "import socket; s=socket.socket(); s.connect(('10.0.0.5', 8080)); s.send(b'Hello'); print(s.recv(1024)); s.close()"
```

Type any message and it will be echoed back.

## Why not test from the same machine?

Use a separate host or VM on the data network. A connection to a local
address can take the kernel's loopback path instead of reaching the DPDK
receive queues. Keep SSH on the management interface.

## Stopping the server

Press `Ctrl+C` to gracefully shutdown the server.

## Architecture

```
┌─────────────────────────────────────┐
│  External Client Machine            │
│  (10.0.0.x)                         │
└────────────┬────────────────────────┘
             │
             │ Network (10.0.0.0/24)
             │
┌────────────▼────────────────────────┐
│  Azure VM                           │
│                                     │
│  eth0 (10.0.0.4) - Kernel/SSH      │
│  eth1 (10.0.0.5) - DPDK Server     │
│         │                           │
│         ├─ DPDK PMD (mlx5)         │
│         ├─ smoltcp TCP/IP          │
│         └─ Echo Server (port 8080) │
└─────────────────────────────────────┘
```

## Notes

- The [server](dpdk_tcp_server.rs) reads `eth1`'s IPv4 address and combined
  channel count before EAL starts. It uses the default gateway or `10.0.0.1`
  if none is detected.
- `DpdkApp` runs one busy-polling worker per queue. Multi-queue operation uses RSS.
- Ctrl+C stops the workers and prints a summary shared across all queues.
