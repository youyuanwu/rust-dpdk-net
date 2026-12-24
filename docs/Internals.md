# Internals

## Multi-Queue ARP Problem

With TCP RSS (Receive Side Scaling), packets are distributed across queues based on 5-tuple hash:

```
TCP packets → hashed by (src_ip, dst_ip, src_port, dst_port) → distributed to queues 0..N
ARP replies → must reach one configured producer queue (default: queue 0)
```

### The Problem

Each queue has its own smoltcp interface with its own ARP cache. When a queue needs to send a packet:

1. Queue N receives TCP SYN from client
2. Queue N needs client's MAC to send SYN-ACK
3. Queue N sends ARP request
4. Client's ARP reply arrives at **queue 0** (not queue N!)
5. Queue N never gets the MAC → timeout

This causes:
- ARP storm: All queues independently sending ARP requests for the same IP
- Connection failures: SYN-ACK can't be sent without MAC address

### The Solution: Bounded Reply Fan-Out

`ArpFanout` creates a preallocated SPSC ring from the producer to each other
participating queue. There is no shared IP-to-MAC map or historical snapshot.

```text
Wire reply -> queue 0 -> original mbuf -> local smoltcp
                 |
                 +-> 42-byte copy -> worker 1 inbox -> local smoltcp
                 +-> 42-byte copy -> worker N inbox -> local smoltcp
```

### Receive and Expiry

1. The producer recognizes structurally valid Ethernet/IPv4 ARP replies.
2. It copies the original Ethernet header and ARP body, excluding padding, into
   each recipient's inbox. It does not normalize addresses or headers.
3. Each worker feeds copies through ordinary smoltcp Ethernet/ARP validation.
   Requests are not copied, avoiding duplicate ARP responses.
4. Neighbor learning and expiry remain local to each smoltcp interface. An
   unrelated reply cannot revive an expired mapping. A delayed copy is learned
   when processed; copies do not carry arrival timestamps.

Devices alternate copied ARP with network packets when both are pending, so
control ingress cannot keep an existing network batch from draining. Network
bursts are consumed in wire order, including successive MAC changes for one IP.
The reactor's existing ingress batch limit bounds total work before egress and
executor yielding. Copies do not allocate or retain mbufs, and remain queued
when the device has no room for a paired TX token.

### Bounds and Overload

Each inbox holds at most 64 inline 42-byte replies. For N workers, payload
capacity is `(N - 1) * 64 * 42` bytes, excluding ring metadata. Each received
reply requires N-1 bounded, nonblocking pushes; there is no transport allocation
after setup.

A full inbox drops only that destination's newest copy. Other workers and the
original wire packet continue normally. Overflow counters and warnings
(at power-of-two counts to limit log volume) report loss. A fresh normal ARP
discovery/reply can recover once the inbox drains; there is no retry queue,
snapshot replay, or group shutdown on overflow.

The producer must keep polling while other workers need discovery or refresh.
Disconnected endpoints are reported; there is no producer replacement or
automatic worker-group supervision. Queued replies can still drain after
the producer stops. Wire ARP on any other queue is counted and warned, then
processed locally without redistribution. Single-queue reply placement is a
deployment contract, not a universal NIC RSS guarantee.

### Configuration and Files

`DpdkApp` attaches endpoints automatically. Set the
[ARP ingress queue](Design/App.md#configurable-arp-ingress-queue) with
`.arp_queue(ArpQueue::Last)` or `.arp_queue(ArpQueue::Index(id))` if replies
consistently arrive on a queue other than zero. This does not change steering.

For manual setup, create endpoints with `ArpFanout::new(&queue_ids)` (queue
zero) or `ArpFanout::with_producer(&queue_ids, producer_id)` and move each into
its matching `DpdkDevice::with_arp_fanout(endpoint)` before constructing the
interface. Queue IDs must be unique and include the producer; all devices must
belong to the same interface/service identity.

This replaces the previous `SharedArpCache`/`with_shared_arp_cache` API.
`DpdkDevice::arp_stats()` exposes queue-local forwarded, received, overflow,
disconnection, and unexpected-queue counters. These count transport operations,
not accepted neighbor updates.

- [arp.rs](../dpdk-net/src/device/arp.rs) - Reply validation and bounded transport
- [dpdk_device.rs](../dpdk-net/src/device/dpdk_device.rs) - smoltcp receive integration