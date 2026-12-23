# Multi-Queue IPv4 Fragment Reassembly

## Status

Proposed design for [#4](https://github.com/youyuanwu/rust-dpdk-net/issues/4).
The isolated [IPv4/TCP reassembly wrapper](../../dpdk-net/src/device/ipv4_reassembly.rs)
and [native tests](../../dpdk-net-test/tests/ipv4_reassembly_test.rs) are implemented.
The wrapper has explicit limits, owns its packet-pool lifetime, and accepts a
monotonic millisecond clock for admission and idle expiry. Its byte limit covers
retained mbuf allocations; normalization additionally allocates one bounded
complete frame, which becomes the caller's responsibility.

The [explicit device ingress and dispatch path](../../dpdk-net/src/device/ipv4_dispatch.rs)
is also implemented: validated ordinary 40-byte-key Toeplitz mapping, bounded
per-worker inboxes, a global completed-frame allocation budget, round-robin ingress,
and idle maintenance. Byte permits remain held through RX-token consumption;
abandoned inboxes are released so they cannot strand the shared byte budget.

The [crate-local application test](../../dpdk-net-util/src/app/tests.rs) uses the
shared prepared-worker runner. It verifies queue-zero fragments completing TCP
exchanges on worker one, including an out-of-order fragmented SYN, invalid TCP
checksum rejection, three-source ingress fairness, unexpected-queue rejection,
idle expiry, monotonic deadline continuity, buffered fragment progress under
local TX backpressure, ordinary-packet retention/order, and buffer reclamation.
Queue zero's application returns before
worker one's exchanges, exercising coordinated fragment/ARP service lifetime.

Production `DpdkApp::run` still prepares no fragment endpoints. There is no public
fragment-mode builder or steering override yet; production qualification,
fail-closed enabled startup, and its unsupported-PMD test remain follow-up work.
smoltcp fragmentation remains disabled. No NIC placement contract has been
packet-qualified by this work.

## Problem

Each RX queue has its own smoltcp interface and TCP sockets. Ordinary incoming
TCP packets reach their worker through four-tuple RSS. IP fragments do not
necessarily follow that same mapping, even when they belong to an established
TCP connection.

Fragments are not necessarily scattered randomly. With a fixed NIC configuration
they may all reach an unclassified queue, commonly queue zero, or follow an
IP-only RSS hash. Neither behavior establishes TCP ownership:

```text
Unfragmented SYN       -> RX queue 1 -> connection owned by worker 1
Fragmented TCP data    -> RX queue 0 -> no connection state on worker 0
Unfragmented TCP data  -> RX queue 1
```

Receiving all fragments together is sufficient for IP reassembly, but not for
delivery to the correct TCP stack. A shared reassembly table alone does not solve
the second problem.

The current [application configuration](../../dpdk-net-util/src/app.rs) requests
nonfragmented TCP RSS. The [workspace smoltcp features](../../Cargo.toml) do not
enable IPv4 reassembly, so default devices still reject fragments. Explicitly
attached device reassembly handles them before smoltcp. ARP reply distribution
is independent of this issue.

## Decision

Preserve four-tuple RSS for ordinary traffic. Add an opt-in, fragment-only
reassembly path before smoltcp:

1. Establish that all supported fragments reach one designated RX queue.
2. Reassemble there, without invoking that worker's TCP stack.
3. Recover the complete TCP tuple.
4. Reproduce the effective RSS mapping for an ordinary packet with that tuple.
5. Deliver the completed packet exactly once to that worker.

Use queue zero initially, sharing its existing continuous-polling dependency
with ARP distribution. This is a deployment contract to establish, not a
universal property of queue zero. No additional polling thread is required.

The mode is disabled by default. Enabling it must not change ordinary TCP
distribution or enable smoltcp's per-interface fragment handling as a fallback.

## Initial Scope

- Receive-side Ethernet II, IPv4, and TCP.
- One configured port and one shared service MAC/IP identity.
- Passive TCP connections, including a fragmented initial SYN.
- IPv4 headers without IP options; TCP options remain supported.
- Single-queue operation through the same reassembly and normalization path,
  with local delivery and no RSS requirement.

IPv6, fragmented UDP/QUIC, VLANs, tunnels, transmit fragmentation, hardware
reassembly offload, and reassembly sharding are future work. Unsupported
fragmented traffic is dropped and counted before entering the reassembly table.
Ordinary traffic retains its existing behavior.

This design does not implement connection migration, cross-worker active-open
ownership, or the remaining work in
[#46](https://github.com/youyuanwu/rust-dpdk-net/issues/46). The multi-queue
active-open guard remains unchanged.

## Data Path

```text
                         NIC
                          |
              +-----------+---------------------+
              |                                 |
       Ordinary IPv4 TCP                  IPv4 TCP fragments
       hardware four-tuple RSS            verified placement
              |                                 |
              v                                 v
       owning RX queue                    RX queue 0
              |                                 |
              |                         validate and reassemble
              |                                 |
              |                         normalize complete packet
              |                                 |
              |                         software four-tuple RSS
              |                                 |
              |                    +------------+------------+
              |                    |                         |
              |                 worker 0                 worker N
              |                 local input          bounded SPSC inbox
              |                    |                         |
              v                    v                         v
       owning smoltcp          smoltcp 0                 smoltcp N
```

Fragments are intercepted in the device ingress path before an RX token reaches
smoltcp. The reassembly worker must not process them through a temporary TCP
interface: that could emit resets or consume listener state on the wrong worker.

ARP keeps its current bounded reply-copy path. Completed IP packets are
transferred to one destination, never broadcast to every worker.

## Fragment Placement Contract

Recognize IPv4 fragments using `MF != 0 || fragment_offset != 0`. The
offset-zero fragment with `MF` set is included; it must not bypass reassembly
merely because transport ports are present.

An enabled multi-queue configuration must establish both:

- Every supported fragment reaches queue zero.
- Ordinary IPv4 TCP continues to follow the captured four-tuple RSS mapping.

Possible mechanisms are a qualified PMD/backend unclassified-queue behavior or
explicit hardware flow rules covering both first and subsequent fragments.
Hardware flow support is device-specific; requesting or validating a rule alone
is not packet-level evidence that the whole contract holds.

For example, the
[DPDK 23.11 virtio driver](https://github.com/DPDK/dpdk/blob/v23.11/drivers/net/virtio/virtio_ethdev.c#L147-L160)
programs `unclassified_queue = 0`. This is a candidate placement mechanism, not
proof that every relevant backend classifies every fragment as unclassified.
The exact PMD/backend combination still needs packet-level qualification.

RSS capability flags and configuration readback do not prove fragment placement.
Do not silently enable this mode on an unqualified device. Query failures,
unsupported steering, or an incompatible effective configuration must produce a
startup error rather than use the existing best-effort RSS warning path.

A supported fragment received outside queue zero is a contract violation: drop
it, increment a placement-error counter, and emit a rate-limited diagnostic.
Do not feed it to local smoltcp or create another reassembly table. Ordinary
traffic may continue, but the violation must remain visible.

## Reassembly and Validation

Prefer DPDK's existing IPv4 reassembly library behind a narrow, single-owner Rust
wrapper. Do not fork smoltcp or introduce a shared mutable interface.

Before handing a fragment to the engine, validate the Ethernet and IPv4 lengths,
version, header checksum, supported header shape, local destination, protocol,
fragment flags, offset, and payload extent. Reject zero-length fragments,
inconsistent flags, non-final payload lengths that are not multiples of eight,
and any extent exceeding the configured datagram limit or IPv4 length limit.
Do not allocate state for traffic outside the supported local receive domain.

The logical identity is:

```text
(ingress domain, source IPv4, destination IPv4, protocol, identification)
```

Use a separate table for each ingress domain. DPDK 23.11's IPv4 table key omits
the protocol; filtering to TCP before table admission makes that field constant
in the initial implementation. Adding UDP later must address protocol isolation
instead of mixing it into the same table.

Accept out-of-order arrival, including the final fragment arriving first. Reject
overlapping ranges, including duplicate ranges, for the current datagram
assembly; do not choose first-wins or last-wins content. Conflicting final sizes
also invalidate that assembly. The conservative duplicate policy may require a
TCP retransmission, but must never deliver ambiguous bytes to different workers.

Keep invalidated keys blocked until their original assembly lifetime ends.
Repeated fragments must not extend that lifetime indefinitely. Missing
fragments, table pressure, and expired state result in counted drops, not partial
delivery. IP identification reuse after expiry must not inherit previous state.
There is no general replay-deduplication guarantee for whole datagrams.

The DPDK wrapper is an implementation gate, not a drop-in assumption:

- Set `l2_len` and `l3_len` correctly before transferring mbuf ownership.
- Verify and enforce the linked DPDK build's fragment-count limit. The inspected
  23.11 installation permits eight fragments per datagram; do not advertise
  arbitrary IPv4 datagram support from that configuration.
- Enforce the validation and overlap policy before handing fragments to C.
  If individual invalidated entries cannot be removed through the public API,
  retain their accounting and rejection marker until engine expiry.
- Handle pending entries, completed chains, and deferred frees without leaks or
  double frees. Run expiry and deferred-free processing even when RX is idle.
- Treat a null reassembly result as "no completed packet": DPDK uses it for both
  incomplete input and errors. Do not invent precise error counters from it.

If the wrapper cannot satisfy these contracts, revisit the engine choice before
implementation proceeds; do not silently weaken the packet or memory policy.

## Normalizing a Completed Packet

DPDK can return a chained mbuf. The current
[mbuf data accessors](../../dpdk-net/src/api/rte/mbuf.rs) expose only the first
segment, and [device RX tokens](../../dpdk-net/src/device/dpdk_device.rs) supply a
contiguous slice to smoltcp.

Copy the completed frame into one bounded, owned contiguous buffer on this slow
path. Do not assume the existing roughly 2 KiB mbuf has room for a reassembled
packet or enlarge every ordinary RX buffer.

Preserve the offset-zero fragment's Ethernet header, set the complete IPv4 total
length, clear fragmentation state, and recompute the IPv4 header checksum.
DPDK 23.11 leaves the completed header checksum zero; passing that directly to
smoltcp would fail normal software checksum validation. Exclude Ethernet padding
and release the original mbuf chain after the copy.

Validate that the completed TCP header is present and structurally usable before
hashing its ports. smoltcp still performs ordinary IP/TCP validation, including
the TCP checksum. Do not mark reassembled packets as checksum-verified or change
the link MTU/TX limits to accommodate larger receive-side datagrams.

## Selecting the TCP Worker

For supported passive flows, the owning worker is the one ordinary incoming
packets with the same tuple would reach:

```text
tuple = (source IPv4, destination IPv4, source TCP port, destination TCP port)
hash = Toeplitz(effective_key, tuple)
worker = effective_reta[hash & (effective_reta_length - 1)]
```

Use the incoming direction, verified tuple byte order, and the same hash variant
as the NIC. Do not use the fragment ID, fragment arrival queue, a new hash key,
or a generic hash modulo the worker count.

After device setup, capture and validate the effective IPv4 TCP RSS flags, key,
hash semantics, RETA, and configured queues. Existing
[RSS query helpers](../../dpdk-net/src/api/rte/eth.rs) are the starting point.
Require a supported Toeplitz profile, a nonempty power-of-two RETA, sufficient
key material, and entries referencing live workers. Driver-specific transforms
such as symmetric hashing are unsupported unless explicitly reproduced and
qualified.

Keep the mapping immutable for the running application. Changes to key, RETA,
flow rules, or queue topology require stopping traffic and restarting the
application; this design does not migrate existing TCP state.

For one queue, the owner is the only worker and these RSS prerequisites do not
apply. In either mode, smoltcp retains the decision whether a connection or
listener exists. The dispatcher must not manufacture connection state.

## Delivery, Fairness, and Resource Bounds

Queue zero is the sole producer of one bounded SPSC inbox per other worker.
Reuse the existing SPSC mechanism, not ARP's fixed-size payload or fan-out
semantics. A completion destined for worker zero uses bounded local input.
Represent complete frames explicitly in the device RX token so they cannot
accidentally re-enter fragment classification or RSS dispatch.

Transfer ownership, not references into another worker's buffers. A full or
disconnected destination drops only its new completed packet, releases its
buffer, increments the appropriate counter, and emits a rate-limited warning.
Never reroute to another worker, broadcast, spin waiting for space, or accumulate
an unbounded retry queue. TCP retransmission is the recovery mechanism.

Give raw RX processing, fragment work, completed-packet inboxes, ARP copies, and
expiry bounded service opportunities. An incomplete fragment is not a reason to
stop polling later packets indefinitely. Fragment floods must not prevent
ordinary ingress, egress, async tasks, or timer maintenance from progressing.
Preserve existing native burst ordering; TCP may still observe ordinary network
reordering while one datagram waits for reassembly.

Local TX backpressure retains the existing conservative RX policy: no additional
ordinary-packet drop policy is introduced. With fragment ingress attached, a full
local TX batch still allows processing fragments in the current bounded native
burst, including fragments behind retained ordinary packets. Ordinary packets
stay buffered in their original order, and local smoltcp delivery waits for TX
capacity. At most one burst is fetched when the native buffer is empty; no
refill occurs until its retained ordinary packets drain.

Consequently, prolonged queue-zero congestion can still slow the shared fragment
service once an ordinary batch is retained. This is accepted backpressure, not
independent per-worker progress or a loss-free guarantee: the hardware RX ring
can eventually overflow. Existing fragment admission and completion-inbox limits
still apply.

Application interface initialization and reactor polling convert the
executor's monotonic `Runtime::now()` into a smoltcp timestamp, rather than
using smoltcp's wall-clock `Instant::now()`. Standalone `Reactor::run` uses
`std::time::Instant::now()`. Direct callers must use the same monotonic clock
domain for initialization and polling. System-clock changes must not alter
assembly retention deadlines.

The enabled mode must have finite limits for:

- Concurrent datagrams and fragments per datagram.
- Reassembled IP length, at most 65,535 bytes including the IPv4 header.
- Retained fragment mbufs/bytes, including invalidated-but-not-yet-freed state.
- Completed inbox entries and bytes, including worker zero's local input.
- Work per poll and assembly lifetime measured from the first observed fragment.

Budget actual retained allocation capacity, mbuf overhead, and table metadata,
not only IP payload lengths. Reserve capacity before allocation or retention;
failure drops input explicitly. Keep a packet-pool reserve for ordinary traffic.
Inbox bounds must account for the configured worker count, not assume a fixed
total merely because each individual inbox is bounded.

Concrete defaults remain an implementation decision backed by memory
measurements. Fragment-count and byte limits are externally visible acceptance
limits, not claims to support every legal fragmentation pattern.

## Application Integration and Lifetime

The proposed integration points are:

| Area | Responsibility |
|------|----------------|
| [Application runner](../../dpdk-net-util/src/app.rs) | Opt-in configuration, placement qualification, effective RSS snapshot, endpoint construction, service lifetime |
| [Ethernet API](../../dpdk-net/src/api/rte/eth.rs) | Strict configuration/readback support and supported steering adapters |
| [Device ingress](../../dpdk-net/src/device/dpdk_device.rs) | Fragment interception, normalized-frame tokens, fair bounded inbox polling |
| [Core runtime](../../dpdk-net/src/runtime/reactor.rs) | Periodic maintenance independent of packet completion |
| [Native bindings](../../dpdk-net-sys/build.rs) | Reassembly APIs and required inline helpers through the existing build pipeline |

Keep TCP sockets and interfaces on their existing workers. Add only the packet
transport and reassembly state required by this path; do not generalize ARP into
a cross-worker protocol framework.

The designated worker must keep polling while any application worker needs the
service. Returning from its own application closure must not prematurely stop
fragment or ARP service. Enabled mode therefore needs coordinated all-worker
completion, followed by stopping admission, dropping pending assemblies and
queued completions with shutdown accounting, and releasing all endpoints before
their mempools.

There is no automatic replacement if the designated worker fails. Surface
producer disconnection and normal worker failures; do not reinterpret a failed
service as successful delivery. Shutdown does not promise to complete TCP FIN
handshakes or outstanding fragment assemblies.

### Ring-Test Startup Seam

`net_ring` cannot satisfy the production RSS readback and placement-qualification
requirements. Do not enable fragment mode on it by suppressing those checks,
advertising fake capabilities, or adding a public steering override.

Separate port qualification from a crate-private prepared-worker runner in the
application module:

```text
DpdkApp::run
  -> configure real port and qualify fragment placement
  -> read effective RSS configuration
  -> validate immutable steering description
  -> shared prepared-worker runner

Crate-local test harness
  -> configure real ring-backed port and software fabric
  -> validate explicit test-owned steering description
  -> test-only preparation helper
  -> shared prepared-worker runner
```

The shared runner owns the existing worker launch, device/interface/reactor
construction, fragment endpoints, application closures, and coordinated service
lifetime. Tests must exercise that same path, not a second implementation of
reassembly, dispatch, or shutdown. Only port setup and the source of the steering
description differ.

The prepared pool must be the actual server RX mbuf pool. The ring fabric
allocates server-bound fragments from that pool, rather than passing buffers from
an unrelated peer pool. This preserves the reassembler's ownership and lifetime
checks instead of weakening them for tests.

Keep the harness and preparation helper under `#[cfg(test)]` in
`dpdk-net-util`'s application module, where they can access the private runner.
The crate already has a dev-dependency on `dpdk-net-test`; reuse its ring, EAL,
and watchdog support without exporting a test API or adding a runtime bypass to
`DpdkApp::run`. Initialize EAL once for the native scenario in that test binary.

Both paths use the same validators for queue IDs, key/hash profile, RETA shape,
fragment queue, and resource limits. The immutable description records its
provenance: production qualification or a software test model. Only the test
helper can prepare the latter for execution; it is not evidence that a PMD has
been qualified and is unavailable in non-test builds.

The fabric and production dispatcher use the explicit test key and RETA, but
expected flow hashes and worker assignments come from independently checked
fixtures. Extend the test fabric to classify all supported fragments, including
offset zero with `MF` set, to queue zero before attempting TCP parsing. Add
explicit fault injection for unexpected placement, loss, reordering, and
malformed fragments; do not weaken the existing fixture's rejection checks.

Implemented pre-launch negative tests reject steering/queue-count mismatches and
pool reserves that cannot fit the prepared pool. Alongside these scenarios, once
the production opt-in exists, test that the ordinary
fragment-enabled `DpdkApp::run` startup path rejects an unsupported ring device
before launching workers. Also test invalid steering descriptions through the
shared validator. Existing fragment-disabled ring application tests remain
unchanged. This preserves the testing design's prohibition on test-only behavior
in normal application startup while making the new packet path testable.

## Observability

Expose queue-local counters for admitted fragments, completed datagrams,
validation/policy rejection, placement violations, known expiry/budget drops,
forwarded/local completions, inbox overflow/disconnection, and shutdown drops.
Keep engine statistics separate where their error semantics are less precise.
Diagnostics are rate-limited and include port/queue and reason; counters remain
available even when logging is suppressed.

At startup, report the designated queue, qualified placement mechanism,
effective RSS mapping identity, and configured resource limits. A successful
startup must not imply packet-level qualification that has never been performed.

## Validation and Implementation Sequence

1. **Qualify the steering contract.** From an independent peer, verify
   offset-zero and nonzero fragments reach the designated queue while ordinary
   flows cover other workers. Record the PMD/backend and effective configuration.
2. **Prove the reassembly wrapper.** Test normalization, policy rejection,
   resource limits, idle expiry, deferred frees, and complete pool reclamation
   with controlled timestamps before connecting it to application sockets.
3. **Add bounded delivery and lifecycle handling.** Verify local delivery, full
   and disconnected destinations, fair polling, and coordinated shutdown.
4. **Exercise production TCP paths through the ring fixture.** Use the
   [crate-local startup seam](#ring-test-startup-seam) to run the shared
   prepared-worker path with an explicit software steering model. Establish a
   flow on a nonzero worker, send fragmented data only through queue zero, and
   verify exact application payload and responses from the original owner.
   Separately verify ordinary fragment-enabled startup rejects `net_ring`.
5. **Validate the integrated path on a qualified PMD.** Software steering proves
   application behavior, not NIC fragment classification or effective RSS.

Required focused cases include:

- In-order, reverse-order, and final-fragment-first assembly.
- A fragmented SYN and fragmented data within an existing connection.
- Ordinary and fragmented packets for multiple same-IP-pair flows assigned to
  different workers; queue zero must not emit a wrong-worker reset.
- Missing fragments, expiry without new traffic, and identification reuse after
  expiry.
- Duplicate/overlapping ranges, conflicting final sizes, malformed lengths,
  bad fragment checksums, and a bad completed TCP checksum.
- Every configured limit at the boundary and just beyond it, including the
  linked engine's fragment-count limit.
- Completed packets larger than an ordinary mbuf, with valid normalized IPv4
  checksums and no truncated segments.
- Placement violations, query failures, unsupported RSS variants, and attempted
  configuration changes.
- Production startup rejection of an unsupported ring device, plus invalid
  test-owned steering descriptions rejected by the shared validator.
- Fragment pressure while ordinary TCP, ARP, egress, and timers keep progressing.
- Full queue-zero TX with remote fragments behind buffered ordinary packets;
  verify completion, retained packet order, and paused refilling until TX resumes.
- A reactor poll preserves an assembly admitted with monotonic timestamps,
  rather than prematurely expiring it using wall-clock time.
- Default-disabled behavior and single-queue local delivery.

Reuse [native test support](../../dpdk-net-test/src/) and the
[multi-queue testing approach](MultiQueueTesting.md). Keep source-defined
watchdogs and resource-conscious test execution. Do not add a new VM test gate
or claim physical-NIC coverage merely from passing ring tests.

## Alternatives

| Alternative | Reason not selected initially |
|-------------|-------------------------------|
| IP-pair hashing for all traffic | Concentrates same-peer connections on one worker and changes the normal fast path |
| Fragment-to-worker affinity cache | Reuses smoltcp reassembly, but requires buffering before the first fragment and another lifetime-sensitive ownership directory |
| Shared reassembly table | Adds synchronization and still requires dispatch to the TCP owner |
| Software dispatch of every packet | Can provide general ownership, but expands scope and adds ordinary-path handoffs |
| Hardware reassembly | Useful future acceleration; device-specific support and completion semantics cannot be the portable foundation |
| Avoid fragmentation through MTU management | Helpful operationally, but does not implement receive-side support |

The designated fragment queue is intentionally a bounded slow-path bottleneck.
If measurements later justify sharding, shard by the complete fragment identity,
then keep the same post-reassembly TCP dispatch. Do not replace four-tuple TCP
distribution with IP-pair hashing to scale this path.

## References

- [Issue #4](https://github.com/youyuanwu/rust-dpdk-net/issues/4).
- [DPDK 23.11 fragmentation/reassembly library](https://doc.dpdk.org/guides-23.11/prog_guide/ip_fragment_reassembly_lib.html).
- [DPDK IPv4 reassembly implementation](https://github.com/DPDK/dpdk/blob/v23.11/lib/ip_frag/rte_ipv4_reassembly.c).
- [DPDK reassembly sample and per-queue table ownership](https://doc.dpdk.org/guides-23.11/sample_app_ug/ip_reassembly.html).
- [Linux packet fanout's defragment-before-distribution option](https://man7.org/linux/man-pages/man7/packet.7.html).
