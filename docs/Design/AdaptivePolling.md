# Interrupt-assisted RX and adaptive polling

**Status: In progress.** The low-level [RX interrupt registration and wait
control](../../dpdk-net/src/api/rte/interrupt.rs) are implemented. The worker
policy, software wake paths and hardware qualification below are still pending.
`DpdkApp` continues to busy poll.

The goal is to let Linux `DpdkApp` workers sleep when there is no work,
without changing how packets move between the NIC, DPDK and smoltcp.

An RX interrupt means **check the queue**, not **one packet arrived**. The NIC
still writes packets into DPDK buffers. The kernel delivers a notification;
the owning lcore still calls `rte_eth_rx_burst()` and processes packets in
batches. There is no kernel TCP/IP data path, extra RX thread or requirement
for DPDK eventdev.

## Proposed API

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
Existing `Reactor::run` and `run_with_batch_size` callers remain busy polling.
Power-aware spin instructions, CPU frequency scaling and NIC interrupt
moderation are separate tuning options, not part of this change.

## What must change

Today the [reactor](../../dpdk-net/src/runtime/reactor.rs) polls bounded ingress,
runs egress, flushes TX, cleans up orphaned sockets and wakes itself on every
yield. The [worker](../../dpdk-net-util/src/app.rs) also continuously yields
while watching for group failure, even when the application is idle. Stopping
only the reactor's self-wake would leave the worker runnable.

- **`dpdk-net-sys` and `dpdk-net`:** expose the required ethdev and epoll
  calls through [bindings](../../dpdk-net-sys/build.rs) and safe
  [queue wrappers](../../dpdk-net/src/api/rte/queue.rs). Keep the interrupt
  registration in a non-cloneable worker-owned guard, not the copyable
  `RxQueue`. Expose a bounded reactor turn that takes `now` and reports
  progress. Let the worker query the next deadline when considering sleep.
  Keep the core crate independent of Tokio.
- **`dpdk-net-util`:** own the waiting policy and Tokio integration. Enable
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
2. After port start and **before launching workers**, the main lcore selects
   a qualified driver policy and collects `rte_eth_dev_rx_intr_ctl_q_get_fd()`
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
4. Within each worker's runtime, watch the **private epoll instance** with
   Tokio `AsyncFd`. Never read or close the PMD-owned descriptor directly.
   Verify enable succeeds, then finish the probe with the driver-specific
   sequence below. Do not require a packet to arrive for startup to succeed.

Start callbacks only after all workers report ready. Use an abortable startup
wait, not a fixed barrier: a failed launch means a worker will never arrive.
On failure, wake and join launched workers, unwind registrations including
those never transferred, and report the port, queue, operation and cause.
Reject unknown interrupt semantics, insufficient vectors and `-ENOTSUP`
explicitly; never silently fall back to `Busy`.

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
  Subscribe to software wakes, arm RX, recheck all work         |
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
3. At the threshold, subscribe to software notifications and service stale
   events. If any were found, return to polling. Otherwise arm with
   `rte_eth_dev_rx_intr_enable()`, then **recheck before sleeping**. Run a
   bounded turn through the normal receive path, preserving any packets it
   dequeues. Recheck software state and deadlines using a fresh timestamp.
   A packet arriving before arming is found by this turn; a later arrival
   is covered by the armed interrupt. Never discard a burst as a probe.
4. If still idle, await RX, software work, the earliest deadline or shutdown.
   On every exit after enable, including work found by the recheck, run the
   driver's finish sequence, reset the idle count and recheck actual work.
   Keep registration and arm state outside the cancellable wait future so
   losing a `select!` branch cannot skip cleanup.

## Wake sources beyond the NIC

| Source | Required behavior |
| --- | --- |
| Protocol timers | After egress, use smoltcp `Interface::poll_delay(now, sockets)` on the reactor's monotonic clock. Zero means stay active; a positive delay gives an absolute wake deadline; `None` means no smoltcp deadline. Include retransmissions, delayed ACKs and connection cleanup. |
| Device maintenance | Take the earlier of the protocol deadline and the next [fragment expiry](../../dpdk-net/src/device/ipv4_reassembly.rs) when reassembly is enabled. Expire incomplete datagrams even if no more packets arrive. |
| Local sockets | Notify the reactor after changes that can create work or move a timer earlier: connect, send, receive freeing TCP window space, close, abort or drop. A write on an otherwise quiet connection must not wait for peer traffic. |
| OS-thread bridges | Bridge commands wake the local handler through its channel. The resulting socket operation must also wake the reactor; waking the executor alone is insufficient. |
| Other queues | After successfully enqueueing an [ARP reply](../../dpdk-net/src/device/arp.rs) or [completed IPv4 frame](../../dpdk-net/src/device/ipv4_dispatch.rs), notify the destination worker. Its own NIC queue may remain empty. |
| Worker lifecycle | Wake all affected workers on failure, TCP/UDP group closure, last callback completion, final drain and cancellation. A changed atomic flag or `Rc<Cell<bool>>` alone cannot wake a parked future. |

Use a coalescing notification per worker with a retained pending bit or
generation and a registered waker. Producers publish work **before** signaling.
Consumers register **before** checking for changes and parking. One wake can
cover multiple updates; queues, socket state and group counters remain the
source of truth. Use a separate broadcast mechanism for group transitions so
one waiter cannot consume another's shutdown notification. Replace the
worker's yield-based lifecycle checks with these waits in non-busy modes.
With no deadlines the worker may sleep indefinitely, but only once all these
wake paths are connected.

Publish TCP and UDP closure from the shared
[`PortRegistry::close`](../../dpdk-net/src/runtime/ports.rs) itself, not
just `WorkerSetup::fail`. Dropping a worker lease and aborting or dropping
the reactor can also close admission. On the first transition, set the
closed flag under the registry lock, release the lock, then wake all
subscribers through a runtime-independent notifier. A late subscriber must
check the flag after registering. Repeated closure is harmless.

## Shutdown and failure

Preserve the [application shutdown contract](App.md#shutdown). A worker whose
callback returned must still service its queue until all callbacks finish.
On group shutdown, wake every worker and use the existing busy drain path for
socket cleanup and buffered TX until all workers finish. On interrupt or wait
failure, signal group failure and follow the existing abort path. Report
cleanup errors as well as the original failure.

Stop starting new waits. On the owning lcore, finish any active wait and
service outstanding notifications according to the driver policy. Do not
wait for a future packet to complete shutdown. Remove the DPDK registration
with `RTE_INTR_EVENT_DEL`, then drop the Tokio registration and private epoll
fd. Only after all workers have exited may the main lcore stop and close the
port. The PMD owns any remaining hardware arm and its descriptor until device
teardown. Apply the same ordering to cancellation and partial startup.

## Validation and rollout

1. **Test seams:** pass a single monotonic clock to the turn, deadline
   calculation and timer wait. Pausing Tokio time alone does not advance
   `std::time::Instant::now()`. Inject an interrupt source at `run_prepared`
   before descriptor validation. [Ring fixtures](MultiQueueTesting.md) lack
   hardware RX interrupts; substitute a fake source, not a production bypass.
   Model both maskable VFIO events and external completion channels.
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
   with multiple MSI-X vectors. Separately test mlx5 and Azure MANA, including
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
