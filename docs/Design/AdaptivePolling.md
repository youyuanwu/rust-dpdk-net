# Interrupt-assisted RX and adaptive polling

**Status: Experimental.** [RX interrupt registration](../../dpdk-net/src/api/rte/interrupt.rs)
and the [core polling policy](../../dpdk-net/src/runtime/polling.rs) are
implemented. Busy polling remains the default. Ring tests use synthetic
notifications; hardware qualification and performance measurements are pending.

The goal is to let Linux `DpdkApp` workers sleep when there is no work,
without changing how packets move between the NIC, DPDK and smoltcp.

An RX interrupt means **check the queue**, not **one packet arrived**. The NIC
still writes packets into DPDK buffers. The kernel delivers a notification;
the owning lcore still calls `rte_eth_rx_burst()` and processes packets in
batches. There is no kernel TCP/IP data path, extra RX thread or requirement
for DPDK eventdev.

## API

```rust
pub enum PollMode {
    Busy,
    Interrupt,
    Adaptive { idle_poll_threshold: std::num::NonZeroU32 },
}

// Illustrative threshold, not a tuned default.
let app = DpdkApp::new().poll_mode(PollMode::Adaptive {
    idle_poll_threshold: std::num::NonZeroU32::new(64).unwrap(),
});
```

| Mode | After a complete idle reactor turn | Trade-off |
| --- | --- | --- |
| `Busy` | Yield to other tasks and immediately poll again | Lowest idle-to-active latency; consumes a core |
| `Interrupt` | Arm RX and wait as soon as the queue is drained | Least idle spinning; more transitions for sparse bursts |
| `Adaptive` | Wait only after N consecutive idle turns | Absorbs short gaps without paying interrupt and scheduling latency |

The policy applies to every queue on the port. The threshold counts turns,
not packets or microseconds; the existing ingress batch limit still bounds work
before yielding. All modes drain sustained traffic by polling. The two waiting
modes share one implementation (`Interrupt` is a threshold of one).
Both schedule a safety recheck after 10 ms of waiting, even on a quiet port
with no protocol timers. This trades periodic idle wakeups for progress when
an RX burst returns zero despite queued packets.
Existing `Reactor::run` and `run_with_batch_size` callers remain busy polling.
Power-aware spin instructions, CPU frequency scaling and NIC interrupt
moderation are separate tuning options, not part of this change.

## Runtime integration

All modes share the [worker runtime](../../dpdk-net-util/src/app/worker.rs).
It polls local work before networking and checks cancellation before parking.
`PollMode` lives in `dpdk_net::runtime` and is re-exported by `dpdk_net_util`.
The [core poller](../../dpdk-net/src/runtime/polling.rs) decides whether a
worker may sleep and registers network wakes through the [runtime and
notifier traits](../../dpdk-net/src/runtime/notifier.rs). They use static
dispatch and do not require `Send` or `Sync`. The [Tokio adapter](../../dpdk-net-util/src/tokio.rs)
provides descriptor readiness and timers without owning the interrupt source.

- **`dpdk-net-sys` and `dpdk-net`:** expose the required ethdev and epoll
  calls through [bindings](../../dpdk-net-sys/build.rs) and safe
  [queue wrappers](../../dpdk-net/src/api/rte/queue.rs). Keep the interrupt
  registration in a non-cloneable worker-owned guard, not the copyable
  `RxQueue`. `RxRegistration` carries only the [RX source](../../dpdk-net/src/api/rte/interrupt.rs)
  and idle threshold to the worker. `NetworkPoller` owns the matching reactor.
  Its `poll_network(cx)` drives a bounded [reactor turn](../../dpdk-net/src/runtime/reactor.rs)
  and returns `Ready` to reschedule or `Pending` after registering the
  network wakes. Only waiting modes allocate an executor registration and timer.
  Call `NetworkPoller::resume` before checking cancellation so the notifier
  observes readiness and finishes any outstanding arm, even on a non-RX wake.
- **`dpdk-net-util`:** provide the Tokio integration. Enable
  Tokio I/O and time drivers on the current-thread runtime for waiting modes
  (including the required `net` and `time` features). Run the reactor alongside
  the application `LocalSet`, not inside its cancellation scope. Never block
  the lcore in `epoll_wait()` or hold a reactor `RefCell` borrow across an
  await.
- **Busy path:** keep the existing runtime without I/O or time drivers,
  scheduling and packet batching. Do not register interrupt descriptors,
  scan timer deadlines or require interrupt support in `Busy` mode.

### Cost of waiting support

Polling under load does not guarantee the same cost as `Busy`. In an isolated
Tokio 1.54.2 `current_thread` experiment mirroring the reactor's self-waking
`block_on` loop, `strace` counted **1,000 `epoll_wait` calls for 1,000 yields**
with I/O enabled, with or without timers, versus zero with both drivers off.
This is a scheduler measurement, not a packet throughput result. Adaptive
mode can pay this cost even before it reaches its idle threshold. Measure
saturated throughput and application task latency before changing scheduling
to amortize driver polls; batching must not starve application tasks.

## Queue setup and ownership

1. Use [EthDevBuilder::rx_interrupts](../../dpdk-net/src/api/rte/eth.rs)
   for waiting modes. It sets `intr_conf.rxq = 1` before `rte_eth_dev_configure()`
   without changing the public `EthConf` fields, RSS flags or descriptor counts.
   For virtio, first configure the same queues and features with RX interrupts
   off, then enable them before queue setup. DPDK 25.11.3
   [reinitializes virtio when requested features change](https://github.com/DPDK/dpdk/blob/v25.11.3/drivers/net/virtio/virtio_ethdev.c#L2268).
   RSS and checksum offloads can each trigger this second initialization,
   overwriting the first set of MSI-X eventfds if interrupts are already
   requested. Roll back only after the first configuration succeeds; a
   rejected first configure must leave an already-running port alone.
2. After port start and **before launching workers**, the main lcore calls
   [`PollMode::register_port`](../../dpdk-net/src/runtime/polling.rs). Busy
   mode skips registration. For waiting modes, the core selects the driver
   policy from the ethdev name (including `mlx5_pci` and `mlx5_auxiliary`)
   and collects `rte_eth_dev_rx_intr_ctl_q_get_fd()`
   for every queue. Reject negative or duplicate descriptors before registering
   any queue. Require exclusive use of independent RX vectors. A successful
   registration is not proof of exclusivity: DPDK 25.11.3
   [converts `-EEXIST` to success](https://github.com/DPDK/dpdk/blob/v25.11.3/lib/ethdev/rte_ethdev.c#L6004).
3. Create one private Linux epoll instance per queue and register the queue
   with `rte_eth_dev_rx_intr_ctl_q(..., RTE_INTR_EVENT_ADD, ...)` on the
   main lcore. Move each registration to its owning worker. The native
   registration is `Send` by construction. Queue state and the epoll descriptor
   stay with the worker. Only that lcore may poll the queue or call enable/disable,
   including startup probes. Interrupt control requires `&mut self`.
   Locking depends only on queue count, not the driver. Single-queue ports
   need no mutex. All multi-queue ports serialize enable/disable calls with
   one per-port lock. RSS steers packets but does not isolate port-level state.
   Never hold the lock while polling packets, dispatching events or awaiting.
4. On the owning worker, pass a borrowed descriptor for the **private epoll
   instance** to `Runtime::register`. `TokioRuntime` duplicates it once per
   queue and registers the duplicate with `AsyncFd`. Never read or close the
   PMD-owned descriptor directly. If notifier registration fails, explicitly
   close the RX source and report both errors if cleanup also fails.
   Verify enable succeeds, then finish the probe with the driver-specific
   sequence below. Do not require a packet to arrive for startup to succeed.

Start callbacks only after all workers report ready. Race the startup barrier
against group cancellation: a failed launch means a worker will never arrive.
On failure, wake and join launched workers, unwind registrations including
those never transferred, and report the port, queue, operation and cause.
Reject unknown interrupt semantics, insufficient vectors and `-ENOTSUP`
explicitly; never silently fall back to `Busy`.

### Virtio startup failure limitation

Staging avoids duplicate allocation on successful setup. It does **not**
fix a separate upstream failure path in DPDK 25.11.3. The virtio PMD
[allocates RX eventfds before enabling MSI-X and binding queue vectors](https://github.com/DPDK/dpdk/blob/v25.11.3/drivers/net/virtio/virtio_ethdev.c#L1468).
If either operation fails, [ethdev restores the previous configuration](https://github.com/DPDK/dpdk/blob/v25.11.3/lib/ethdev/rte_ethdev.c#L1646).
With both interrupt flags restored to off, [virtio close skips eventfd cleanup](https://github.com/DPDK/dpdk/blob/v25.11.3/drivers/net/virtio/virtio_ethdev.c#L377).
Stopping and closing the port cannot reliably recover those descriptors.

With the installed 25.11.3 PMD and a simulated one-queue transport, three
failed enable attempts or three failed queue-vector bindings each left three
eventfds open after close. Verify MSI-X provisioning before startup. Treat a
vector setup failure as terminal for that process; correct the configuration
and restart rather than retrying in place. Do not close PMD-owned fds directly.

### Interrupt handling depends on the driver

`rte_eth_dev_rx_intr_disable()` does not universally mask the queue. Select
the policy by qualified PMD and configuration, not by guessing from an errno.
The initial candidates are:

| Policy | What consumes the notification | How to finish a wait or probe |
| --- | --- | --- |
| Maskable RX, e.g. virtio with VFIO MSI-X | `rte_epoll_wait()` dispatches the EAL callback that reads the eventfd. | Disable RX to mask the queue, then dispatch pending events. A disable error is fatal. |
| Completion channel, mlx5 and MANA | EAL leaves `RTE_INTR_HANDLE_EXT` descriptors unread. The PMD's disable call retrieves a completion event. | Dispatch readiness and call disable to acknowledge the event, including on a non-RX exit. Success consumes one event; `-EAGAIN` means no event was available, **not** that the queue was disarmed. Other errors are fatal. |

For completion channels, retain the possible outstanding one-shot arm across
active turns. A timer, software wake or successful recheck can win before
the completion arrives. Before the next sleep attempt, service any late
notification and acknowledge queued completions until `-EAGAIN`. Then enable
for the new wait and recheck work. A stale event racing with enable must
cause another turn, not be discarded while continuing to sleep. Qualify
rearming after `-EAGAIN` on each target; do not enable a profile that cannot
reliably deliver the next wake. Never generalize this errno exception to
other drivers or operations.

Use `rte_epoll_wait(..., timeout = 0)` for dispatch. Drain notifications
according to the selected policy, then clear Tokio readiness only after a
nonblocking wait reports no events. For external handles, an empty epoll
result alone does not prove the completion channel is empty. An event is a
reason to poll, not evidence that a packet is still queued.

## Idle transition

```text
  Poll one bounded turn <--------------------------------------+
       |                                                       |
       +-- work or idle count below threshold --> yield --------+
       |                                                       |
       v                                                       |
  Arm RX, recheck packets, poll software readiness              |
       |                                                       |
       +-- work found or deadline due ------------------+       |
       |                                                |       |
       v                                                v       |
  Await RX, software wake, timer or shutdown ---> finish wait --+
```

1. Run the normal turn, including egress, TX flush and socket cleanup. Reset
   the idle count on progress. A batch limit hit, buffered RX, pending TX or
   immediately due protocol work keeps the worker active. Yield between turns
   even when blocked on TX; an RX interrupt cannot signal TX capacity.
2. Count a turn as idle only if all work sources are quiet. In particular,
   `PollIngressSingleResult::None` alone is insufficient:
   [DpdkDevice::receive](../../dpdk-net/src/device/dpdk_device.rs) can consume
   a fragment without delivering a frame, or stop because TX is full.
3. At the threshold, service stale events. If any were found, return to
   polling. Otherwise arm with
   `rte_eth_dev_rx_intr_enable()`, then **recheck before sleeping**. Run a
   bounded turn through the normal receive path, preserving any packets it
   dequeues. Recheck software state and deadlines using a fresh timestamp.
   This catches arrivals before arming unless the PMD consumes a burst without
   delivering packets. Never discard a burst as a probe.
4. If still idle, await RX, software work, the earliest deadline or shutdown.
   Cap the timer at 10 ms from the recheck timestamp on every driver, including
   when the reactor has no deadline. Earlier protocol or fragment deadlines win.
   On every exit after enable, including work found by the recheck, run the
   driver's finish sequence, reset the idle count and recheck actual work.
   The poller's optional `InterruptWait` retains the source, idle counter,
   armed state, notifier and timer across turns. The notifier must capture
   the observed edge before the drain and
   clear only that edge after a successful drain.

A zero-length burst is not proof of an empty queue. With DPDK 25.11.3
[virtio split rings](https://github.com/DPDK/dpdk/blob/v25.11.3/drivers/net/virtio/virtio_rxtx.c#L1010),
64 undersized frames followed by a valid packet before arming produced zero
delivered packets on recheck. The next burst delivered the valid packet,
but no new interrupt was required for that already-queued packet. Queue count
reported zero and descriptor status returned `-ENOTSUP`. The safety timer
ensures another turn without relying on those queries. Scheduling delays and
multiple discarded bursts can still increase delivery latency.

## Wake sources beyond the NIC

| Source | Required behavior |
| --- | --- |
| Protocol timers | After egress, use smoltcp `Interface::poll_delay(now, sockets)` on the reactor's monotonic clock. Zero means stay active; a positive delay gives an absolute wake deadline; `None` means no smoltcp deadline. Include retransmissions, delayed ACKs and connection cleanup. |
| Device maintenance | Take the earlier of the protocol deadline and the next [fragment expiry](../../dpdk-net/src/device/ipv4_reassembly.rs) when reassembly is enabled. Expire incomplete datagrams even if no more packets arrive. |
| Local sockets | On every wake the worker polls the application `LocalSet` before the network turn. A task that writes, connects, frees window space or closes a socket and then goes pending gets an egress turn before the worker can park. |
| OS-thread bridges | Bridge commands wake the local handler through its channel. The handler runs inside the same `LocalSet`, so the next network turn sees its socket operations without a separate socket notification. |
| Other queues | After successfully enqueueing an [ARP reply](../../dpdk-net/src/device/arp.rs) or [completed IPv4 frame](../../dpdk-net/src/device/ipv4_dispatch.rs), notify the destination worker. Its own NIC queue may remain empty. |
| Worker lifecycle | Wake affected workers on failure, TCP/UDP group closure or last callback completion. Once shutdown starts all workers busy poll through the final drain. |

The [bounded SPSC inbox](../../dpdk-net/src/device/inbox.rs) owns notification.
Producers publish a message before signaling the single consumer. Before
parking, `Reactor::poll_software_ready` polls the local inboxes and port
leases. Each inbox registers the current task before checking the ring, so
an earlier enqueue is visible and a later one wakes the task. Only the normal
receive path dequeues frames. On sender drop the inbox wakes its consumer,
which drains queued frames before observing disconnection exactly once.
Neither the producer nor the reactor needs a
table of peer wakers or a stable task identity across waits.

The [worker coordination](../../dpdk-net-util/src/app/coordination.rs) uses separate Tokio
barriers for startup, callback completion and drain completion. Each wait
also observes the group's cancellation token. Cancellation is terminal, so
no barrier is reused after a waiter is cancelled. Active workers check an
atomic flag and poll the token only before parking. TCP and UDP admission can close separately
when a worker lease or reactor is dropped. On first closure,
[`PortRegistry::close`](../../dpdk-net/src/runtime/ports.rs) publishes the
closed flag, releases the registry lock and notifies the attached leases.
Each lease rechecks the flag after registering for closure.

## Shutdown and failure

Preserve the [application shutdown contract](App.md#shutdown). A worker whose
callback returned must still service its queue until all callbacks finish.
On group shutdown, wake every worker and use the existing busy drain path for
socket cleanup and buffered TX until all workers finish. On interrupt or wait
failure, signal group failure and follow the existing abort path. Report
cleanup errors as well as the original failure.

Stop starting new waits. On the owning lcore, finish any active wait and
service outstanding notifications according to the driver policy. Do not
wait for a future packet to complete shutdown. Drop the notifier to deregister
and close the duplicate, remove the DPDK registration with `RTE_INTR_EVENT_DEL`,
then close the original private epoll fd.
Only after all workers have exited may the main lcore stop and close the
port. The PMD owns any remaining hardware arm and its descriptor until device
teardown. Apply the same ordering to cancellation and partial startup.

## Validation and rollout

1. **Test seams:** `Runtime::now()` supplies the monotonic clock for both
   network turns and the absolute deadline passed to `Runtime::sleep_until()`.
   The Tokio adapter uses Tokio's clock even when paused. The [worker tests](../../dpdk-net-util/src/app/tests.rs)
   observe the poller's own waker and require RX to wake without advancing
   virtual time, independently of the safety timer and the test timeout.
   The [polling tests](../../dpdk-net/src/runtime/polling/tests.rs) use a
   deterministic runtime for deadline, cancellation and teardown checks.
   The [mock PMD](../../dpdk-net-test/src/mock/interrupt.rs) registers independent
   eventfds as DPDK virtual-device vectors. Successful armed RX enqueues signal
   the queue once. The normal `PollMode::register_port` path registers, arms,
   masks and drains them through ethdev and EAL. The `test-utils` feature admits
   `net_mock` as a maskable driver; this does not qualify VFIO or completion
   channels. Keep separate deterministic tests for late completion events.
2. **Transition tests:** inject work before enable, between enable and recheck,
   and between recheck and wait. Exercise timer wake -> disable returns
   `-EAGAIN` -> late completion during polling -> next idle cycle -> new RX.
   Require delivery exactly once and a successful subsequent wake. Test
   duplicate fds, concurrent timer and RX, cancellation, partial launch and
   failures at each setup/teardown step. Check errors and registration cleanup.
3. **Worker tests:** cover idle TCP/UDP sends, timer-only retransmission, TX
   backpressure, cross-queue ARP, fragment expiry and shutdown. Park a peer,
   then close each registry via lease drop and reactor abort without NIC
   traffic. Verify the peer wakes and exits. Check idle workers actually park
   rather than repolling ready futures. Keep busy-mode tests unchanged.
4. **Driver qualification:** first exercise nested epoll and VFIO eventfd
   handling in the [local QEMU virtio environment](../../tests/infra-local/README.md)
   with multiple MSI-X vectors. Compare open eventfd counts before setup and
   after teardown with interrupts alone, with RSS and with non-RSS checksum
   offloads. Test failed MSI-X setup in a disposable process. Separately test
   mlx5 and Azure MANA, including
   the late-completion sequence above. For each PMD record the device, vector
   configuration and queue count. Test single and multiple queues, repeated
   idle-to-burst cycles on each queue independently and explicit rejection of
   unsupported configurations. Passing virtio does not qualify either NIC.
5. **Performance gate:** compare all modes on the same pinned cores, NIC and
   RSS configuration. Measure idle CPU per worker, wakeups, interrupts,
   epoll calls per turn, first-response p50/p99 after idle, application task
   latency, sustained throughput and packet drops. Collect syscall counts
   separately from throughput runs. Sweep thresholds under sparse, bursty and
   saturated traffic. Require a published saturated `Adaptive` versus `Busy`
   comparison and review any regression before recommending a profile.

## References

- [DPDK ethdev RX interrupt APIs](https://doc.dpdk.org/api/rte__ethdev_8h.html)
- [DPDK epoll API](https://doc.dpdk.org/api/rte__epoll_8h.html)
- DPDK 25.11.3: [EAL event consumption](https://github.com/DPDK/dpdk/blob/v25.11.3/lib/eal/linux/eal_interrupts.c#L1230), [mlx5 completion handling](https://github.com/DPDK/dpdk/blob/v25.11.3/drivers/net/mlx5/mlx5_rxq.c#L1312), [MANA completion handling](https://github.com/DPDK/dpdk/blob/v25.11.3/drivers/net/mana/rx.c#L631)
- [DPDK L3 forwarding power management example](https://doc.dpdk.org/guides/sample_app_ug/l3_forward_power_man.html)
- [Tokio AsyncFd readiness](https://docs.rs/tokio/latest/tokio/io/unix/struct.AsyncFd.html)
