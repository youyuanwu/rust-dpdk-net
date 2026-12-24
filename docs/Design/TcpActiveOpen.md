# RSS-Aware Multi-Queue TCP Active Opens

## Status

Implemented for [#46](https://github.com/youyuanwu/rust-dpdk-net/issues/46):
shared port leases, RSS-aware allocation/rechecks, explicit source-port validation,
and opt-in application integration. Unconfigured multi-queue and ARP-sharing
reactors still reject active opens before allocating ports, buffers, or sockets.
Single-queue connects and multi-queue listeners retain their existing behavior.

Native qualification covers DPDK 23.11.7 `net_virtio` with QEMU 8.2.2 in-process
RSS (`mq=on,rss=on,hash=on`, vhost disabled), two queues, and an independent Linux
peer. A separate opt-in profile covers two-queue NetVSC with a MANA VF
(see below). Other PMDs remain unsupported. Backend identity and stable configuration
are deployment contracts: runtime checks validate the PMD and effective RSS shape,
not the hypervisor's identity. Other versions/queue counts need deployment
qualification.

The design follows implemented AF_XDP and F-Stack approaches: select a
nonconflicting source port whose **reply tuple** reaches the initiating worker.
Prior-art source inspection is separate from the native qualification below.

## Problem and Decision

Each RX queue owns independent smoltcp TCP state. Sending through a worker's TX
queue does not determine where the NIC delivers its SYN-ACK:

```text
Worker 1 sends SYN -> remote server
Remote SYN-ACK -> RSS selects queue 0 -> no matching TCP state
```

Use opt-in RSS-aware source-port selection plus shared TCP port reservations.
Establish both ownership and placement before allowing smoltcp to send a SYN.
Keep sockets and packet processing worker-local; no connection migration or
cross-worker packet forwarding is required.

Initial scope is ordinary IPv4 TCP on one DPDK port and one local IPv4 address
per worker group. IPv6, UDP policies, explicit receive-flow rules, hot reload,
and multi-address RSS groups are out of scope. Fragment support remains
[independent](IpFragmentation.md); active-open enablement does not enable it.
Low-level users must not bypass reservations by inserting unmanaged TCP sockets
into an RSS-enabled group's socket sets.

## RSS Placement Contract

Reuse [Ipv4TransportRss](../../dpdk-net/src/device/ipv4_dispatch.rs), also exported
as `Ipv4TcpRss` for fragment dispatch:

- Ordinary, nonsymmetric Toeplitz with a 40-byte key.
- IPv4 TCP hashes both IP addresses and both transport ports, without
  field-selection or input-transformation variants.
- A nonempty power-of-two RETA within the helper's supported size.
- Every RETA entry names a configured worker, and every worker is reachable.
- The NIC indexes the RETA using the low hash bits.
- No overriding flow rule or alternate RSS context changes reply placement.

After device configuration/start and before launching workers, capture the
effective hash flags/key and full RETA using
[EthDev readback](../../dpdk-net/src/api/rte/eth.rs). Bind the immutable policy
to that port instance, local address, and queue membership. Missing information,
unsupported profiles, or mismatched membership fail enabled startup; never use
the existing best-effort RSS warning path as an active-open fallback.

Readback alone cannot prove the hash algorithm, transformations, or wire
placement on every PMD. Enabling production support requires a qualified
PMD/backend profile and packet-level evidence against an independent peer.
Do not expose an arbitrary key/table override as production qualification.
The ring-backed `net_mock` PMD implements RSS programming and readback.
TCP and UDP integration tests use `DpdkApp` startup and independently check
the PMD's queue choices against a reference Toeplitz implementation.

The application owns stable RSS configuration for the group's lifetime,
including retained closing sockets. Recheck hash flags/key, RETA, and queue
configuration before each new connect; serialize control-plane queries as
required by the PMD, separately from the port-reservation lock.
Failures or changed settings invalidate admission across the group and produce
explicit errors/diagnostics. Rechecking is not an atomic lock against external
configuration changes or ongoing protection for existing connections.

### Azure NetVSC with a MANA VF

For a dedicated Azure data NIC, use `netvsc_mana_tcp_rss(vf)` with the
NetVSC port as `eth_dev`, its associated MANA VF port ID as `vf`, and
`arp_queue(ArpQueue::Last)`. This is a separate IPv4 TCP profile, not a
relaxation of the virtio allowlist. Do not combine it with UDP RSS.

The two ports must have the same MAC, two RX queues, the standard 40-byte
Microsoft key, and only the nonfragmented IPv4 TCP hash flag. NetVSC must
report 128 alternating entries `[0, 1, ...]`. Recheck both ports before each
open. The MANA PMD has no RETA query: the VF uses ordered receive work queues,
not a programmable copy of NetVSC's table. Stable VF association and matching
steering on both paths are deployment requirements, not proven by readback.

On Azure F2als_v7 with DPDK 25.11.3 and Linux 7.0.0-1024-azure, the
independent Toeplitz calculation matched all 1,751 client ingress packets
from a Linux TCP peer (17 connections, split 9/8), including SYN-ACKs and
FINs. Against a DPDK peer, all 1,648 client ingress packets matched across
16 connections (8/8). Both used the private on-link data subnet and busy
polling. These checks do not qualify arbitrary queue counts or live VF changes.

## API and Integration

Implemented APIs:

- `DpdkApp::tcp_active_open_rss()`: disabled by default; prepares the qualified
  policy and one shared `TcpPortRegistry` before worker launch.
- `Reactor::new_with_tcp_ports(...)` and `with_tcp_rss(policy)`: low-level group
  construction. Validate port/address/queue identity and configure once, before
  creating TCP sockets.

`Reactor::new` retains standalone single-queue behavior with private port
ownership. `TcpStream::connect` keeps its current signature and synchronous
initiation semantics; `wait_connected()` still awaits the handshake.
Without a valid policy, the existing multi-queue guard remains.

Policy preparation must be fallible and clean up any configured device/pool
on failure before launching lcores. `DpdkApp::run` may retain its documented
startup panic surface; redesigning the runner's error API is separate work.

The [bridge worker](../../dpdk-net-util/src/bridge/worker.rs) already passes source
port zero, so it uses the common allocator rather than gaining another port
allocator. HTTP/gRPC adapters retain their existing dialing and error paths.
Do not change HTTP driver lifetimes, add a transport abstraction, or extract
another crate.

## Connect Sequence

1. Validate admission, endpoints, and unchanged RSS settings.
2. Select the IPv4 source address using smoltcp's destination-aware selection.
   Use that same explicit local endpoint for hashing and `socket.connect`.
   In RSS mode it must match the group's address. For routed connections,
   hash the remote IP, not the gateway; ARP still resolves the gateway.
3. For source port zero, scan the existing `49152-65535` range once with
   wraparound. Atomically reserve an unused candidate satisfying:

   ```text
   reply = (remote IP, local IP, remote port, candidate local port)
   hash = Toeplitz(effective key, reply)
   owner = effective RETA[hash & (RETA length - 1)]
   owner == initiating RX queue
   ```

4. For an explicit source port, check both reservation availability and that
   same placement condition. Never silently rewrite an ineligible port.
5. Only after reservation, allocate buffers and configure/add the smoltcp
   socket with its lease. Setup failure releases the unused reservation.
   Then return the connecting stream.

Reuse the [existing allocator](../../dpdk-net/src/runtime/port_allocator.rs)
range/wraparound logic. Do not assume `hash % worker_count`, disjoint fixed port
ranges, consecutive RETA contents, or a driver-default key. Source-port tables
and reverse-Toeplitz calculation are optional later optimizations, not initial
correctness requirements.

## Shared Ownership and Lifecycle

Use one `Arc<Mutex<...>>` registry per port/address group. Hold the mutex only
for bounded allocation/reservation/release, never across awaits or packet I/O.
Worker-local, reference-counted leases attach to reactor socket entries:

- Outbound ports are exclusive across the group, even for different remotes.
  This preserves the current port-level exclusion rather than adding tuple reuse.
- Listeners may share a port across distinct queues, but cannot overlap outbound
  reservations. Duplicate binds on one queue fail.
- Listener backlog sockets, replacements, and accepted streams retain that
  queue's listener lease. Dropping a listener must not release a port still
  owned by accepted or pending connected sockets.
- Failed binds/backlog replacement must roll back new state without leaking
  sockets or reservations. Dropped connected backlog sockets use retirement,
  not immediate removal that bypasses pending reset cleanup.
- Cancelled/failed connects retain their lease until reactor cleanup releases
  the socket's tuple, including pending resets under TX backpressure.
- Graceful close and TIME_WAIT retain leases through the existing
  [orphan cleanup](../../dpdk-net/src/runtime/reactor.rs). Do not copy AF_XDP's
  early-reap ten-second hold-down or introduce forced early reaping.

For every `DpdkApp` worker, callback completion leaves its application tasks,
sockets, and reactor active until all callbacks finish. Applications must await
work they want to complete gracefully before returning. At group shutdown, the
runner cancels local tasks, resets unclosed TCP sockets, closes UDP sockets, and
polls abandoned FIN/reset/TIME_WAIT sockets and buffered TX until cleanup completes.
Socket handles from that scope become inactive, but their entries and TCP leases
remain owned until the handles are dropped. Still-owned sockets after local task
cancellation fail shutdown explicitly; late drops safely remove their entries
after reactor stop. Queue reservations are never forcibly released from live handles.

Callback completion triggers group shutdown; a separate worker-completion counter
is decremented after local cleanup. All reactors, including queue zero's
ARP/fragment service, remain polling until every worker is complete. Application
tasks may create sockets after their callback ends, but not after group shutdown.
No application or cleanup timeout is supported; normal TCP timers still apply.

A fatal worker exit closes admission for the group and triggers coordinated
shutdown with explicit failure reporting. Do not release its live ports for
reuse by surviving workers or attach replacement reactors to that group.
Restart/hot-reload reuse guarantees require a separate design; this work does
not promise TCP timing guarantees beyond the existing smoltcp lifecycle.

## Errors

Keep existing typed errors and add only placement-specific distinctions:

| Failure | Connect error |
|---------|---------------|
| Missing/unsupported policy or closed group | `Unsupported` |
| Explicit port already reserved | `AddrInUse` |
| Explicit port selects another queue | `WrongQueue`, mapped to `AddrNotAvailable` |
| No eligible unused ephemeral port | `NoEphemeralPorts` |
| RSS/queue query failure | `Device(Errno)`, preserving the cause |
| Effective configuration changed | `RssChanged`, mapped to `Unsupported` |
| smoltcp setup failure | Existing `InvalidState` / `Unaddressable`, with rollback |

Diagnostics identify the port, initiating queue, and failed contract. Rejections
must not add a socket, retain an unused lease, or emit a SYN. Listener conflicts
remain `ListenError::AddrInUse`; bridge callers receive errors, not timeouts
caused by knowingly unsteerable connects.

## Acceptance Gates

1. **Unit/lifecycle:** published Toeplitz vectors and an independent reference;
   non-round-robin RETAs; eligibility plus occupancy; exhaustion/wraparound;
   explicit-port rejection; source selection; listener sharing/exclusion;
   cancellation, bind/setup rollback, resets, close, and TIME_WAIT reclamation.
   Inject changed/read-failing RSS and assert rejection before reservation/SYN.
2. **Deterministic packet path:** two workers, with optional four-worker coverage,
   concurrently connect to the same peer endpoint. Verify distinct ports, every
   packet's tuple/owner, exact 1 MiB exchanges through 4 KiB socket buffers,
   routed-peer hashing, queue-zero ARP progress after its callback returns,
   cancellation before and after SYN, TX backpressure, and final socket/mbuf/lease
   reclamation. Use the real reactor/socket/bridge paths. Software steering proves
   application behavior, not PMD RSS.
3. **RSS-capable qualification:** an isolated approved VM/backend or dedicated
   physical NIC with an independent Linux server. Capture effective key/flags/RETA
   and actual RX queue evidence for SYN-ACK, data, and close on every worker.
   Verify unsupported startup, query failures, cancellation/failure under traffic,
   and cleanup. Qualify only the tested PMD/backend profile; do not touch host
   management interfaces. No receive-flow rules are installed by this mode.

These ownership, lifecycle, software packet-path and native virtio gates are
implemented. The software case exercises bridge connects after queue zero's callback
completion, late peer discovery after queue zero's callback returns, and cancellation
of background tasks with leaked socket handles. Existing single-queue and fragment dispatch regressions
remain covered. Extending native support requires qualification, not merely
passing ring tests.

TCP and UDP now share the internal port-reservation and RSS snapshot/mapping
mechanisms through protocol-specific public types. Fixed-peer UDP adds a separate
opt-in and qualification; TCP ownership and FIN/TIME_WAIT behavior are unchanged.
See [UDP client semantics](App.md#fixed-peer-udp-clients).

## Native Qualification

Verified on 2026-12-05 using two isolated KVM guests, VFIO/no-IOMMU on the client
data NIC, and Linux 7.0.0-44 on the peer:

- On-link and routed cases each ran eight simultaneous clients, four per worker,
  with exact 1 MiB echoes through 4 KiB TCP buffers.
- The independent verifier checked every observed TCP packet against the
  captured 40-byte key and full RETA, including SYN-ACK, data and FIN delivery.
  Each worker received exactly 4,194,304 payload bytes in each case.
- Changing RSS after traffic on two live connections returned `RssChanged`
  before a new socket/buffer/SYN and failed the worker group with explicit
  reporting. Startup rejection, resets/backpressure, cancellation, port reuse
  and worker panic are additionally exercised by focused Rust tests.

The [TCP RSS tools and instructions](../../tests/e2e/tcp-rss/README.md) describe
building the Rust client, running the Linux peer, collecting native logs, and
verifying on-link, routed and fault cases. They are manual tools, not CI steps.
The `test-utils` feature admits `net_mock` for software RSS tests. It must
not be used to bypass native qualification.

## Prior Art

Reviewed on 2026-12-05:

- [AF_XDP RSS design](https://github.com/youyuanwu/rust-xdp-net/blob/8e45d3c0a725222c481f4fd0993ed38d8dd766c9e79f9fd6b4c2c2d3a6eb0c4b/docs/RSS.md):
  actual Linux RSS querying, eligible-port scanning, shared leases, and deterministic
  two-worker acceptance; physical-NIC qualification remains outstanding.
- [F-Stack RETA setup](https://github.com/F-Stack/f-stack/blob/52514377b89750ffc03a93f401c22d2d4f269d5f/lib/ff_dpdk_if.c#L1092),
  [reply check](https://github.com/F-Stack/f-stack/blob/52514377b89750ffc03a93f401c22d2d4f269d5f/lib/ff_dpdk_if.c#L4530),
  and [port allocator](https://github.com/F-Stack/f-stack/blob/52514377b89750ffc03a93f401c22d2d4f269d5f/freebsd/netinet/in_pcb.c#L1031):
  programs a matching key/round-robin RETA and combines eligible ports with local
  FreeBSD PCB collision checks. Its modulo formula depends on that table; it is
  not our stronger group-wide exclusive-port policy. Explicitly bound ports bypass
  its automatic RSS-selection path.
- [F-Stack reverse-hash setup](https://github.com/F-Stack/f-stack/blob/52514377b89750ffc03a93f401c22d2d4f269d5f/lib/ff_dpdk_if.c#L4597):
  prepares the final key before device configuration. Its mlx5 caveat reinforces
  that readback alone does not prove wire placement.
