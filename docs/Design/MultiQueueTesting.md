# Multi-Queue and RSS Testing

## Status

The ring-backed transport, two-/four-queue application coverage, and ARP
regressions are implemented:

- [Transport tests](../../dpdk-net-test/tests/multiqueue_ring_test.rs) cover queue
  isolation, ownership, saturation, cleanup, and a software hash known-answer test.
- [Application tests](../../dpdk-net-test/tests/multiqueue_app_test.rs) run
  `DpdkApp` against a smoltcp peer with software steering, eight fixed TCP flows,
  two echo exchanges per connection, and cross-queue ARP learning. Two queues
  remain the default; four queues are explicitly selected.
- [ARP regression tests](../../dpdk-net-test/tests/multiqueue_arp_test.rs) verify
  MAC replacement before the old mapping expires, a real TCP echo using the new
  MAC, and same-MAC lifetime refresh with explicit smoltcp timestamps. They also
  cover unrelated-reply expiry, rejection of original invalid frames, bounded
  saturation/recovery, network-RX fairness, and reply order within a burst.
- Shared support lives in the test crate's source modules:
  [Rust mock PMD](../../dpdk-net-test/src/mock/mod.rs),
  [EAL setup](../../dpdk-net-test/src/eal.rs), and
  [the in-source watchdog](../../dpdk-net-test/src/watchdog.rs).

The fixture is an RSS-capable software PMD and requires no privileged host
setup. The separate virtio gate below remains proposed.

The goal is to test application behavior under deterministic multi-queue packet
delivery without requiring a physical NIC, root access, hugepages, or VMs.
A separate integration gate will validate actual RSS configuration through virtio.

## Current Coverage

- [Lcore tests](../../dpdk-net-test/tests/lcore_test.rs) exercise multiple EAL
  lcores, closure launch, and waiting, but do not configure Ethernet queues.
- [Multi-queue ring tests](../../dpdk-net-test/tests/multiqueue_ring_test.rs)
  transfer distinct packets through two RX/TX queue pairs, verify lcore and queue
  isolation, preserve ownership on a full ring, and reclaim pending packets.
- [Multi-queue application tests](../../dpdk-net-test/tests/multiqueue_app_test.rs)
  verify fixed hash/queue assignments on every TCP packet, echo results from every
  configured worker, malformed/unsupported frame rejection, and queue 1 or 3
  resolving a peer through ARP replies delivered only to queue 0.
- [Multi-queue ARP tests](../../dpdk-net-test/tests/multiqueue_arp_test.rs) drive
  the production devices and bounded ARP-reply transport synchronously across two
  queues. They isolate neighbor expiry from wall-clock waits, incoming IPv4
  traffic, and incidental ARP learning.
- [Application echo](../../dpdk-net-test/tests/app_echo_test.rs) and
  [TCP async echo](../../dpdk-net-test/tests/tcp_echo_async_test.rs) use
  `net_ring0` with one enabled lcore.
- [UDP async tests](../../dpdk-net-test/tests/udp_async_test.rs) exercise a
  single-queue virtual device. Multiple sockets are not multiple RX queues.
- [Local VM infrastructure](../../tests/infra-local/README.md) already exists,
  and its [HTTP test](../../tests/e2e/playbooks/http_server_test.yml) uses
  `--hw-queues 2` with in-QEMU RSS as a smoke test.

The remaining coverage gap is effective RSS configuration and distribution
through a real RSS-capable PMD.

## Two Different Contracts

| Contract | Test environment | What a passing test establishes |
|----------|------------------|--------------------------------|
| Application configuration and deterministic delivery | Rust `net_mock` PMD and DPDK rings | The ethdev configuration, RSS readback, RX interrupts and worker dispatch agree with the independent test model |
| RSS configuration and packet steering | RSS-enabled QEMU virtio, optionally a physical NIC | The PMD accepts the requested configuration and received packets follow the effective key, hash types, and RETA |

`net_ring` supports multiple queues but does not calculate RSS hashes or implement
RSS configuration callbacks. It exposes software FIFOs through the Ethernet API.
Sending to a particular TX ring does not simulate NIC receive-side hashing.

The [mock driver](../../dpdk-net-test/src/mock/mod.rs) is registered before
test EAL initialization. `RingPort::new` probes a `net_mock` device and retains
the peer-facing rings. Pass its port ID to `DpdkApp` without starting it, or
use `start` / `start_with_interrupts` for a directly managed fixture.
Use `port.inject(packet)` for normal RSS delivery. Direct
`port.rx[queue].enqueue(packet)` bypasses steering for queue-specific tests.

Both paths signal the selected queue's nonblocking eventfd once after arming
and successful publication. TX and failed enqueues do not signal. By default
EAL drains the eventfd and the PMD masks the queue on disable. Use
`RingPort::new_with_interrupt_mode` with `InterruptMode::Completion` to
register an external semaphore eventfd instead. Disable then consumes one
event or returns `-EAGAIN` without disarming the queue. The PMD owns the
vectors and descriptors until reconfiguration or close. The same `RxInterrupt` guards
used by hardware must be dropped before teardown. This verifies the production
configuration path, not hardware behavior.

## Decision

Build a small test-only PMD around existing DPDK rings, not a new ring data
structure or a handwritten TCP peer.

Use:

- Rust ethdev callbacks for queue setup, RX/TX bursts, interrupts and RSS.
- DPDK's scalar `rte_softrss()` to calculate Toeplitz hashes.
- A fixed test key and power-of-two redirection table (RETA).
- An existing smoltcp-based peer to initiate and verify TCP exchanges.
- The production `DpdkApp`, `DpdkDevice`, reactor, and socket paths on the server.

Keep the harness in the existing test crate. Avoid a new production device
abstraction or a generic network simulation framework.

## Architecture

```text
Single-queue test peer
        |
        | peer TX ring
        v
net_mock ingress
  parse packet -> hash tuple -> lookup RETA
        |
        +--> server RX ring 0 --> application worker 0
        +--> server RX ring 1 --> application worker 1
        +--> server RX ring N --> application worker N

Application worker TX rings
        |
        v
Software NIC fabric -> peer RX ring -> test peer
```

Server RX and TX rings are distinct. Unlike the existing loopback setup, worker
TX packets must not loop back into that worker's RX queue.

The fabric drains application TX rings into the single-queue peer RX path.
The mock classifies traffic returning to the application for both server and
outbound TCP/UDP client tests.

### Execution Model

- Select two enabled EAL lcores by default, or four for the optional application
  scenario, including the main lcore. Each is an application worker with one
  RX/TX queue, as in production.
- Run the peer and fabric on a separate controller OS thread, outside the enabled
  application lcore set. Otherwise `DpdkApp` would count the controller as another
  worker and request another queue.
- Keep each reactor and its sockets on their owning thread; do not move `!Send`
  connection state between workers.
- The controller is the sole producer of server RX rings and sole consumer of
  server TX rings in the fabric. The shared fixture uses DPDK's
  default MP/MC synchronization so shared Rust handles do not rely on an
  unenforced SP/SC precondition.
- Use DPDK-supported non-EAL-thread ring and mempool operations on the controller;
  do not rely on an EAL lcore ID or per-lcore mempool cache there.

Use a separate peer port and mempool where needed to reuse the existing
`DpdkDevice` and reactor rather than implementing a TCP stack in the harness.

### Steering Model

The PMD hashes ordinary unfragmented IPv4 TCP/UDP and plain IPv6 TCP tuples.
ARP, IPv4 fragments and traffic outside the enabled hash types go to queue 0.

For incoming IPv4 TCP:

1. Validate frame lengths and headers, including the IPv4 header length.
2. Extract source/destination IPv4 addresses and source/destination TCP ports in
   the order and host byte order required by `rte_softrss()`.
3. Calculate the hash using the configured 40-byte key.
4. Compute `index = hash & (reta.len() - 1)`.
5. Enqueue the packet into `server_rx[reta[index]]`.

Multiqueue ports expose a 64-entry RETA. The normal builder programs a
round-robin table. The PMD supports masked updates and readback and rejects
entries outside the configured queue range.

Queue-zero ARP placement is a fixture default, not a hardware guarantee.
The [configurable ARP tests](#configurable-arp-tests) bypass only the mock's
ARP steering when testing a nonzero producer. Unexpected or
malformed fixture traffic fails the test with an explicit diagnostic rather
than silently falling back to queue 0.

Tests compare the selected queue to independent reference vectors. The
`test-utils` feature allows `net_mock` in the RSS policy. RX interrupt
registration does not require a driver-name exception.

### Native Helpers

Keep generic native bindings in the [sys crate](../../dpdk-net-sys/build.rs).
Bind exported ring/port lifecycle functions directly and wrap static-inline
ring transfers and software hashing alongside the existing
[C wrappers](../../dpdk-net-sys/src/wrapper.c). Driver-only bindings are private
to the test crate. Its [build script](../../dpdk-net-test/build.rs) uses
[version-matched headers](../../dpdk-net-test/vendor/dpdk/README.md) and
generates wrappers for inline DPDK driver helpers.

Keep raw pointers private to the test crate's ring fixtures. Export reusable
ring/packet ownership helpers, EAL setup, and the watchdog from their respective
source modules, while flow fixtures, classifiers, and scenario orchestration stay
in the integration tests. The sys additions are low-level FFI only; do not add a
general-purpose PMD abstraction or test-only behavior to `DpdkApp`.

## Application Integration

Create the ring-backed server port before calling `DpdkApp::run()` and pass its
actual port ID to the builder. The app should discover its enabled lcores and
configure the matching number of queues normally.

The app configures RSS through ethdev and queries the effective settings for
strict TCP and UDP clients. Both multiqueue TCP echo and UDP client tests cover
busy, interrupt and adaptive modes. TCP echo runs busy with `First` (also
`Index(1)` on four queues) and both waiting modes with each interrupt
behavior under one EAL initialization, recreating
the ports and pool each time. Every server
queue must signal an RX eventfd in each waiting mode and none in busy mode.
Before TCP traffic, each waiting worker pauses its clock. A blocking task
prevents automatic timer advancement, waits for the runtime to park, and
injects one frame into that worker's queue. The worker must drain it without
advancing virtual time. A wall-clock deadline fails the test if RX does not
wake the worker; an eventfd write alone is not proof of a wake. Before the
peer starts traffic, the probe also requires exactly one successful PMD
acknowledgment in completion mode and none in mask mode. An empty disable
or an eventfd read by EAL does not count as a PMD acknowledgment.

The [mock PMD regression](../../dpdk-net-test/tests/mock_pmd_test.rs) also
programs a non-round-robin RETA and checks TCP and UDP client admission against
readback. Hash zero must select queue one, not `hash % queues`.

The [fragment reassembly tests](IpFragmentation.md#ring-test-startup-seam) use a
different entry point because the proposed production mode requires strict RSS
readback and placement qualification. The
[crate-local harness](../../dpdk-net-util/src/app/tests.rs) supplies an explicit
steering model from mock RSS readback to the same private worker runner used by normal
`DpdkApp::run`. It does not add a public steering override or fake PMD
capabilities. Production startup still supplies no fragment endpoints; adding
the qualified opt-in and testing rejection of unsupported PMDs remain future
work. The existing fragment-disabled application scenario is unchanged.

All workers bind the same server IP and TCP listening port. Each reports its
queue/lcore ID, verified request flow identity and round, and completion through
thread-safe test channels. The fabric independently checks wire tuples against
the fixed flow/hash/queue fixtures. Do not share socket state between workers.

The default application test runs its first connection on queue 1 with two queues, or
queue 3 with four, before queue 0 handles any TCP flow. All ARP packets go to
queue 0. The report requires an ARP request from that initial nonzero queue, a
peer ARP reply delivered to queue 0, and successful echoes on the initiating
queue. It also requires a distinct lcore and completion event for every queue.

The eight flow fixtures specify independently calculated hashes and their
four-queue assignments, with two connections per queue. The two-queue RETA folds
those queue IDs modulo two, giving four connections per queue. Neither mode
derives expected assignments from the classifier being tested.

## Initial Test Cases

TCP echo, flow affinity, initial shared ARP learning, MAC replacement, same-MAC
refresh, and optional four-queue execution below are implemented.

| Case | Required assertions |
|------|---------------------|
| Two-queue TCP echo | Both queues accept at least one predetermined flow; every payload is echoed correctly; reported worker queue matches the expected queue |
| Flow affinity | Repeated packets and exchanges on each connection stay on its expected RX queue |
| Shared ARP | An ARP reply delivered only to queue 0 enables a connection assigned to queue 1 (two-queue mode) or queue 3 (four-queue mode) to complete |
| ARP MAC replacement | A changed MAC learned only on queue 0 propagates to another worker before its old entry expires; subsequent output uses the new destination MAC |
| Same-MAC ARP refresh | An unchanged mapping learned again on queue 0 extends another queue's neighbor lifetime beyond its original expiry, without incidental learning |
| Four-queue extension | All four workers serve their expected flows and complete; queue 3 resolves ARP through queue 0; insufficient CPU affinity is an explicit prerequisite failure |

Choose fixed tuples that cover every queue. Record independently checked expected
hashes or queue assignments for those fixtures, so the classifier is not its own
only oracle. Verify the small hash wrapper against published known-answer vectors,
including tuple byte order.

Do not assert equal packet counts across queues: different TCP flows can generate
different numbers of ACKs, retransmissions, and ARP exchanges. Queue coverage,
flow ownership, payload integrity, and bounded completion are the correctness
criteria, not throughput or a statistically even random distribution.

The shared ARP and MAC replacement cases must use a real peer exchange, not
pre-populated neighbor entries in every server stack. Their fixtures must
demonstrate that the relevant reply entered queue 0 and that the connection was
served by a different queue.

### Same-MAC Refresh Without Incidental Learning

Checking the destination MAC immediately after an unchanged ARP reply is not
sufficient: the worker may still have its original neighbor entry. Normal incoming
IPv4 traffic can also refresh smoltcp's neighbor expiry and mask a missing
forwarded ARP refresh.

Use the same ring/device fixture with a focused `DpdkDevice` and
`smoltcp::Interface` test driven by explicit poll timestamps. Do not add a clock
configuration API to the production reactor or wait for a real-time expiry.

1. Deliver the peer's ARP reply only to queue 0 at time `t0`, then poll queue 1
   to learn the mapping through the copied wire reply.
2. Deliver an identical reply only to queue 0 at `t1`, before the original
   neighbor entry expires. Poll queue 1 so the refresh must propagate.
3. Advance queue 1 past the original expiry but remain before the refreshed
   expiry. For the current 60-second lifetime, example times are `t0 = 0`,
   `t1 = 30`, and a probe at 61 seconds.
4. Trigger a local TCP transmission without first receiving another peer packet.
   Require a TCP frame addressed to the cached peer MAC without an ARP discovery
   request. A stalled transmission or renewed ARP resolution fails the case.

Between initial learning and the probe, allow only the controlled refresh and its
injection. Exclude other incoming IPv4 traffic, ARP requests/replies, and unrelated
neighbor updates that could refresh the same entry. Do not let
the peer answer a discovery request and turn a failed refresh into a passing
exchange. The case must fail if identical replies stop reaching the consumer,
even when MAC replacement still works.

The implemented expiry test also checks an unrefreshed entry at 61 seconds as a
negative control, then verifies that the refreshed entry expires at 91 seconds.
The MAC replacement case inspects queue 1's first SYN before handing it to the
real smoltcp peer, so later traffic cannot mask use of the old MAC. It then
completes a TCP echo and graceful closure using the new mapping. Neither scenario
writes directly to a consumer's neighbor cache.

An unrelated peer's reply at 61 seconds must not revive the original peer's
expired mapping. Replies with another destination MAC, another target IP, or
malformed ARP headers must not become accepted mappings after transport.
Saturation pauses a consumer while queue zero receives more replies than the
inbox can hold, then verifies counted loss, network-packet progress, and recovery
on a fresh reply. Ordered replies in one RX burst must leave both stacks using
the newest wire mapping.

### Configurable ARP tests

The [selectable SPSC producer](App.md#configurable-arp-ingress-queue) has
these regressions in addition to the queue-zero baseline:

- Select `Last` and deliver replies only to `port.rx[1]` with two queues or
  `port.rx[3]` with four. Require queue 0 and, with four queues, another
  nonzero consumer to transmit to the learned MAC without renewed discovery.
  Repeat MAC replacement, FIFO burst ordering and timed refresh on two queues.
- Select `Index(1)` with four queues to exercise an interior queue. Reject
  `Index(4)` before worker launch. With one queue, verify `Last` resolves to
  queue 0. Check endpoint order with unsorted queue IDs.
- With `Last` selected on two queues, deliver a reply only to queue 0. Verify
  local processing, an `unexpected_queue` increment and no copy to queue 1.
  A subsequent reply on queue 1 must still reach queue 0.
- In interrupt and adaptive modes, serve the first TCP flow on queue 0
  with a nonzero producer and require a single ARP discovery. The separate
  [paused-clock worker test](../../dpdk-net-util/src/app/tests.rs) checks
  that a copied reply wakes queue 0 without NIC input or a timer.

On Azure NetVSC/MANA, record opcode and RX queue for each wire ARP frame.
Qualify `Last` only if replies consistently reach the last configured queue
across repeated runs. A nonzero-queue warning alone does not identify a reply.
Check two-queue TCP echo for connection retries, VF traffic and clean shutdown
before lifting the benchmark restriction.

## Isolation, Failure Handling, and Cleanup

EAL cannot be reinitialized after cleanup within one process. Each multi-queue
integration-test binary has one EAL scenario. Cargo already runs those binaries
as separate processes; the tests do not spawn another child process. Future
independent queue-count scenarios must use separate binaries or runner invocations.
Keep EAL initialization and `DpdkApp::run()` on the same thread. Serial test
annotations alone do not provide this lifetime guarantee.

For ordinary development and CI:

- Use `--no-huge`, `--no-pci`, and `--no-shconf`; do not combine `--no-huge`
  with `--in-memory`, which DPDK 23.11 rejects.
- Give every scenario unique ring/device names and an EAL file prefix. Disable
  telemetry when it is unnecessary.
- Select CPUs from the process's allowed affinity set rather than assuming
  logical CPUs start at zero. Do not assume lcore ID equals queue ID.
- Start with two queues, approximately 1024 mbufs per queue, small descriptor
  rings, and a small fixed set of flows.
- Give connection establishment, exchanges, barriers, and process lifetime
  explicit deadlines. An in-source watchdog exits the integration-test binary
  after 90 seconds for the TCP echo scenarios and 20 seconds for the
  ring transport test if the scenario or its cleanup hangs. Cancel and join the
  watchdog on normal completion or unwinding.
- Surface controller errors, worker failures, unexpected ring saturation, and
  incomplete queue coverage as failures, not logs followed by success.

The required multi-queue CI job must provide at least two eligible CPUs. An
unsupported local environment should receive a visible prerequisite diagnostic;
four-queue execution is explicitly selected with `DPDK_NET_TEST_QUEUES=4`.
The application scenario accepts only 2 or 4 and defaults to 2 when the variable
is absent. Requesting four queues with fewer than four eligible CPUs fails before
EAL initialization rather than skipping or falling back. The ring-transport and
controlled-time ARP binaries continue to use two queues.

Define mbuf ownership at each transfer: successful enqueue transfers ownership;
failed enqueue leaves ownership with the caller. Bound retries, diagnose queue
backpressure, and free all packets retained by the fabric during failure cleanup.
Received mbufs must be returned to their original pools.

The PMD transfers same-pool TX mbufs directly. For a separate application
pool it copies into the fixture pool before freeing the original. A full ring
or exhausted destination pool leaves the unsent original with the caller.
The transport test retries after backpressure and checks both pools recover.
This prevents queued TX packets
from outliving the app pool when `DpdkApp::run()` returns. Each ring retains
its own pool until all queued packets have been freed.

After graceful TCP closure and worker completion events, the controller drains
and checks all rings, drops its peer/device state, and only then releases the
worker return barrier. A scoped controller thread cannot outlive EAL teardown.
The TCP and UDP client harnesses stop and join their peers on unwind. A peer
error or panic cancels the same worker group, including parked workers and
barrier waiters. Failed launches and worker panics must leave the port count
and the process's eventfd and epoll counts unchanged.

An application can close the ethdev while the fixture still owns the vdev.
Before starting or stopping an ethdev the fixture checks the live name-to-ID
mapping. Removing the vdev by name remains necessary even if the old port ID
has been reassigned.

On an unrecoverable hang, the watchdog reports the timeout and exits only its own
integration-test binary with a nonzero status. This intentionally skips destructors
and any remaining tests in that binary; Cargo reports the executable as failed.
Controller or worker failures during the application scenario also terminate the
binary explicitly rather than unwinding while other lcores may still access native
resources. The fixture must never change host NIC bindings, routes, hugepage
allocation, or unrelated runtime files.

## VM Multi-Queue Smoke Test

Extend the existing [local QEMU infrastructure](../../tests/infra-local/README.md)
rather than building another VM framework.

The existing VM HTTP E2E is configured to run its server with two queues.
The server's data NIC enables QEMU's in-process RSS while retaining KVM CPU
acceleration. Existing HTTP and benchmark requests provide smoke coverage;
the test does not assert exact RSS settings, queue coverage, or flow placement.

### Optional RSS Configuration Gate

A dedicated RSS correctness gate is outside the smoke test's scope. If added
later, it should:

1. Define the intended RSS key, enabled hash types, and complete RETA in the test
   fixture independently of PMD readback. Record expected queue assignments for
   the fixed traffic tuples.
2. Enable multiple virtio queue pairs and negotiate RSS support explicitly.
   Multiple queues alone are not proof that configurable RSS is available.
3. Run the normal production `DpdkApp` RSS configuration path. Surface the results
   of its RETA/hash programming operations to the gate; errors fail the gate even
   if application startup continues after a warning.
4. Query the effective RSS key, enabled hash types, and RETA after device start.
   Require each to match the intended configuration exactly. Missing capability,
   query failures, or any mismatch fail the gate before traffic assertions.
5. Send the fixed TCP flows from a peer, including flows mapping to nonzero queues.
6. Assert observed worker queue IDs match the independently expected assignments,
   every required queue receives a flow, and echo exchanges complete.

Readback is evidence that the intended configuration took effect, not a way to
choose new expected settings. A driver-default key or fallback RETA must not become
the test's oracle merely because packets distribute consistently under it.

Select a QEMU backend that actually implements negotiated RSS; QEMU offers both
in-process and eBPF implementations with different host requirements.

This gate validates DPDK/virtio integration, not the behavior or performance of a
particular physical NIC. Physical NIC runs remain an optional compatibility gate.

## Delivery Order

1. Ring-backed two-queue transport, deterministic steering, `DpdkApp`
   TCP/shared-ARP coverage, MAC replacement, and same-MAC refresh are implemented.
   Run the three binaries with:

   ```sh
   cargo test --locked --jobs 2 -p dpdk-net-test \
     --test multiqueue_ring_test --test multiqueue_app_test \
     --test multiqueue_arp_test -- --test-threads=1
   ```

2. The optional four-queue application scenario reuses the same fixture. Run it
   in a separate invocation, because EAL cannot be reinitialized in-process:

   ```sh
   DPDK_NET_TEST_QUEUES=4 cargo test --locked --jobs 2 -p dpdk-net-test \
     --test multiqueue_app_test -- --test-threads=1
   ```

   It has also been verified on noncontiguous CPUs and with insufficient CPU
   affinity to check the prerequisite diagnostic.
3. The existing VM HTTP E2E is configured as an RSS-enabled two-queue smoke test.
   Exact RSS configuration and steering assertions remain optional future work.

Do not expand the first stage into outbound source-port steering, NIC benchmarking,
or a custom PMD. Outbound client affinity can later use a separately declared
bidirectional steering model; the initial server-side harness does not validate it.

## References

- [DpdkApp design](App.md)
- [Current application runner](../../dpdk-net-util/src/app.rs)
- [Ethernet configuration and RSS helpers](../../dpdk-net/src/api/rte/eth.rs)
- [ARP reply transport](../../dpdk-net/src/device/arp.rs)
- [Device integration](../../dpdk-net/src/device/dpdk_device.rs)
- [DPDK 23.11 ring PMD documentation](https://doc.dpdk.org/guides-23.11/nics/pcap_ring.html)
- [DPDK 23.11 ring PMD source](https://github.com/DPDK/dpdk/blob/v23.11/drivers/net/ring/rte_eth_ring.c)
- [DPDK Toeplitz hash library](https://doc.dpdk.org/guides-23.11/prog_guide/toeplitz_hash_lib.html)
- [DPDK virtio RSS support](https://doc.dpdk.org/guides-23.11/nics/virtio.html)
- [QEMU RSS implementations](https://www.qemu.org/docs/master/devel/ebpf_rss.html)
