# Limitations

This document describes the current limitations and constraints of the `dpdk-net` crate.

## smoltcp TCP Stack Limitations

### Basic Congestion Control

smoltcp implements simple congestion control, not advanced algorithms like CUBIC or BBR. This affects throughput on high-latency or lossy networks. For data center use cases with low-latency, reliable networks, this is less of an issue.

### Limited TCP Options

smoltcp does not support advanced TCP features:
- No TCP Fast Open (TFO)
- No Selective Acknowledgment (SACK)
- No Explicit Congestion Notification (ECN)
- No TCP window scaling beyond basic support

### Fixed Socket Buffers

smoltcp uses fixed-size socket buffers configured at socket creation time. This limits the number of concurrent connections that can be efficiently handled, as memory is pre-allocated rather than dynamically sized.

## Architecture Limitations

### Single-Threaded Per Queue

Each hardware queue is processed by a single thread. There is no work-stealing between queues, so uneven load distribution can occur if RSS hashing produces an imperfect distribution of connections.

### Single ingress queue for ARP replies

Wire ARP replies must consistently reach the [configured producer](Design/App.md#configurable-arp-ingress-queue)
(default: queue 0); this is a deployment contract, not a universal RSS
guarantee. Other queues receive bounded copies of actual replies through
`ArpFanout` and keep independent smoltcp neighbor lifetimes. A full inbox drops
the newest copy with a counter and warning; recovery requires a later reply or
normal ARP discovery. The producer must keep polling, and there is no automatic
producer replacement. Unexpected wire ARP on another queue is reported and
processed locally, not redistributed. See [Internals](Internals.md).

### No Connection Migration

Packets that arrive on the wrong queue (due to RSS hash collisions or asymmetric routing) cannot be migrated to the correct queue. The packet is processed by the receiving queue's smoltcp instance, which may not have the connection state.

### Multi-Queue TCP Active Opens

Multi-queue active opens require shared TCP ownership and an explicit RSS policy.
`DpdkApp::tcp_active_open_rss()` supports the qualified QEMU/virtio profile.
For two-queue Azure NetVSC/MANA use the separate, TCP-only
`DpdkApp::netvsc_mana_tcp_rss(vf)` profile with `ArpQueue::Last`.
Both require stable steering;
unconfigured or unsupported reactors still return `ConnectError::Unsupported`.
Other PMDs, IPv6 active-open policies and live connection migration remain
unsupported. Single-queue behavior is unchanged.
See [the design and qualification](Design/TcpActiveOpen.md) and
[#46](https://github.com/youyuanwu/rust-dpdk-net/issues/46).

### Multi-Queue UDP Clients

Fixed-peer IPv4 clients use `UdpSocket::connect` with an independent UDP RSS
policy. `DpdkApp::udp_client_rss()` supports the qualified two-queue QEMU/virtio
profile and may be combined with TCP RSS. Missing policies and unsupported PMDs
return errors before socket allocation or transmission. Existing unrestricted
UDP binds remain available but do not guarantee client reply placement.
Peer changes, IPv6 RSS clients, and fragmented UDP are unsupported. See
[UDP client semantics and qualification](Design/App.md#fixed-peer-udp-clients).

### Idle CPU and RX interrupts

Busy polling is the default and can consume a full core even when idle.
`DpdkApp` offers experimental [interrupt and adaptive modes](Design/AdaptivePolling.md)
for PMDs with dedicated RX interrupt descriptors. Setup errors fail startup
rather than silently falling back. There is no driver allowlist. Verify
one-shot wakeups, nonblocking disable and rearming on the target device:
`-EAGAIN` from disable is treated as an empty completion, not a mask failure.
Waiting modes schedule a safety poll after 10 ms
even without traffic, because a driver can return zero packets with more
queued. Self-waking tasks, TX backpressure and shutdown draining can still
keep a worker busy.

DPDK 25.11.3 virtio can [leak eventfds on MSI-X setup failure](Design/AdaptivePolling.md#virtio-startup-failure-limitation)
even after port close. Check vector availability and restart the process
after correcting the failure rather than retrying in place.

## Protocol Limitations

### TCP-Focused

UDP provides asynchronous datagram operations and RSS-aware fixed-peer IPv4
clients. It has no automatic delivery acknowledgment, retransmission, or graceful
flush; applications must handle packet loss and finish exchanges before closing.

### IPv6 Untested

While smoltcp supports IPv6, the multi-queue RSS configuration has not been tested with IPv6 traffic.

### No TLS

The library provides raw TCP streams. TLS must be integrated separately using crates like `rustls` or `tokio-rustls`.

### Static IP Configuration

IP addresses must be configured statically. There is no DHCP client support.

## Deployment Limitations

### Requires Root and Hugepages

DPDK requires:
- Root privileges (or specific capabilities)
- Hugepage memory allocation
- Access to `/dev/hugepages` or equivalent

This prevents use in unprivileged containers without host configuration.

### Hardware NIC Required for Production

Production deployments require a DPDK-compatible NIC with a supported PMD (Poll Mode Driver). Virtual devices (`net_ring0`, `net_null0`) are only suitable for testing.

### No Hardware Offloads

The following hardware offloads are not implemented:
- TCP Segmentation Offload (TSO)
- Large Receive Offload (LRO)
- TCP/UDP checksum offload
- Receive Side Coalescing (RSC)

All packet processing is done in software by smoltcp.

## Known Issues

### Memory Usage

Each queue requires its own smoltcp interface with dedicated socket buffers. With many queues and connections, memory usage can grow significantly.

### Graceful Shutdown

`DpdkApp` keeps local tasks and sockets active after an individual callback returns.
When all callbacks finish, it cancels local tasks and resets unclosed TCP sockets.
Applications must await graceful work and close streams/servers before returning.
Socket handles must be dropped by shutdown; escaped handles cause an explicit
cleanup error and retain their entries until dropped.
Pending FIN/reset/TIME_WAIT cleanup has no deadline and can wait indefinitely for
an unresponsive peer. Low-level reactor users must maintain polling themselves.

## OS Thread Bridge Limitations

### Extra Copy Overhead

The bridge relays data through `tokio::sync::mpsc` channels, adding one memcpy per direction. This adds ~1-5µs latency per hop. For maximum throughput, run code directly on lcores via `DpdkApp::run`.

### No Zero-Copy

Data is copied between `Bytes` buffers and DPDK mbufs. True zero-copy would require exposing mbuf lifetimes across threads, conflicting with DPDK's per-thread mempool caching.
