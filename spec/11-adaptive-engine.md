# Specification 11: An Adaptive Engine

> **Status:** `DRAFT` (#142). `pylond`'s engine (Plane 2) stops polling a
> whole CPU. It sweeps continuously while a handoff is in flight, and
> otherwise sleeps until a deadline it already knows, a sign that an
> input changed, or a slow fallback sweep.

## 1. Motivation

The engine runs `poll_once` in a loop on a CPU of its own (spec 02 §1),
pausing `SWEEP_INTERVAL_NS` (333 ns) between sweeps with `TPAUSE` or
`WFET`. The CPU is fully busy at all times, whether or not there is
anything to do: `pylond` uses 1.01 CPUs in every overcommit run.

A measurement (tag `archive/engine-idle-measure`,
`pylon/bench/overcommit/engine-idle/`) counted what the sweeps do. It
ran the five overcommit scenarios on a nested test VM, two 4-vCPU VMs
on three CPUs, at sweep intervals of 333 ns, 10, 50 and 100 µs, twice:

- **The engine has nothing to do about 98% of the time.** Under load,
  400 to 1,640 sweeps a second change anything, under 1% of sweeps have
  a revocation or a wake in flight, and 98.3% to 99.3% of the time falls
  in quiet stretches of 50 µs or more (9% to 98% in stretches of 1 ms or
  more).
- **Sweeping every 10 to 100 µs costs nothing measurable today.** Work
  per second stayed within 97.4% to 101.4% of the default, inside the
  run-to-run spread of about 3%. `noisy`'s median round trip and
  `pylond`'s handoff, wake and park histograms didn't move.
- **The reason is the handoff.** It takes about 100 µs, most of it the
  VMM's 40 to 60 µs park and wake (#54), which hides up to 100 µs of
  engine delay. The handoff count, about 14,100 per run at every
  interval, is set by the time quantum, not by how quickly the engine
  notices demand.

So a sleeping engine would give back almost a whole CPU per host at no
cost today. But once #54 brings a handoff near the 3 to 6 µs target, a
50 to 100 µs sweep would be the largest delay in it. A slow sweep alone
is not the design; the engine must still react at once to what is
in flight, and soon to what changes.

### Why not `io_uring`

The engine waits on plain memory writes: guest telemetry, the VMM's
vCPU states, `scx_pylon`'s `woken` masks. `io_uring` doesn't observe
memory; with `SQPOLL` it polls a CPU anyway; a wake through the
scheduler takes tens of microseconds; and it is often disabled on
hardened hosts. This spec uses the waits the engine needs: a timed
wait, an `eventfd`, and a BPF ring buffer.

## 2. Goals & Non-Goals

**Goals**
- While no revocation or wake is in flight, the engine sleeps, and its
  CPU is idle.
- A handoff in flight is driven as today: the same sweeps, the same
  8 µs grace, the same re-signals.
- Every deadline the engine already computes is met within a few
  microseconds of when it would be met by polling.
- A change the engine must react to quickly wakes it at once: a donor
  parking, a vCPU giving its core back, a parked vCPU woken by KVM, a VM
  registering or leaving.
- Everything else is noticed within a bounded fallback interval.
- No worse than polling on any measured scenario.
- `poll` stays available and is the default until bare-metal results
  justify switching (§8).

**Non-Goals**
- **Giving the engine's CPU to tenants.** It stays outside `--cores`.
  Host housekeeping may use it while the engine sleeps.
- **Changing the arbitration policy.** `poll_once` makes the same
  decisions; only when it runs changes.
- **Faster handoffs.** That is #54.
- **Guest-initiated wakeups.** The guest is untrusted and reports
  through the guest agent every 1 to 50 ms; the fallback covers it
  (§3.4).

## 3. Design

### 3.1 What the engine reads, and what wakes it

| Input | Written by | How it changes | Wakes the engine through |
|---|---|---|---|
| Donor state and `yield_count` during a revocation | VMM | Within µs of the request | In flight: the engine keeps sweeping (§3.2) |
| Recipient still `PARKED` after an assignment | VMM | Tens of µs | In flight: the engine keeps sweeping |
| An orphaned donor still running | VMM | Until its next exit | Its re-signal deadline |
| A vCPU giving its core back (`PARKED`, `yield_count` moved, no revocation) | VMM | Any time | VMM doorbell (§3.5) |
| A `PARKED` vCPU becoming `RUNNING` without a core | VMM | Any time | VMM doorbell |
| `woken` mask bits set | `scx_pylon` | Any time | BPF ring buffer (§3.6) |
| VM registered, removed, policy changed | Plane 1 | Rare | Fallback sweep (§3.7) |
| `runnable_threads`, `head_wait_tsc`, `guest_heartbeat`, `stranded_work_bitmap`, `in_critical_section` | Guest agent / `pv-pylon` (untrusted) | Every 1 to 50 ms | Fallback sweep (§3.4) |
| `next_timer_tsc` (guest), `park_timer_deadline_tsc` (VMM) | Guest / VMM | When re-armed | Their value is a deadline (§3.3); a change by doorbell or fallback |
| Host RX doorbell (needed only with `park=vmm`, spec 08 §7.8) | Nobody yet (tests only) | — | Fallback sweep |
| Revocation deadline, `FORCE_HANDOFF_US`, re-signal backoffs, `WOKEN_DEMAND_US`, `WOKEN_GRANT_HOLD_US`, `TIMER_GRANT_HOLD_US`, `SHARE_ROTATION_US`, `VCPU_ROTATION_US`, `FLOOR_PREEMPT_INTERVAL_US`, `SPARE_CORE_TENURE_US` | Engine | Known when set | Deadline (§3.3) |

Metering (`meter_core_residency`, the woken time in
`track_woken_vcpus`) accrues the time since the last sweep, so it is
right at any interval. Its counters are as current as the last sweep;
the metrics exporter reads them at most once a second.

### 3.2 Engine states

```text
            in flight, or next deadline < spin_us
     +-------------------------------------------------+
     v                                                 |
  SWEEP --(nothing in flight, next deadline >= spin_us)--> ARM --> SLEEP
     ^                                                 |          |
     +--------------(the arming sweep acted)-----------+          |
     +----(deadline, doorbell, BPF event, fallback)---------------+
```

- **SWEEP.** As today: `poll_once`, then `pause_cycles` for
  `SWEEP_INTERVAL_NS`. The engine stays here while anything is in
  flight: a core `Revoking`, a recipient not yet woken
  (`wake_signalled_tsc` non-zero or still `PARKED` since assignment),
  or an orphaned donor being signalled. It also stays while the next
  deadline is less than `spin_us` (default 20 µs) away: a sleep that
  short costs more than it saves. And it stays for `linger_us`
  (default 0) after the last sweep that found something in flight, or
  after a wake-up by a doorbell or a `scx_pylon` record (§3.10).
- **ARM.** The engine announces that it is going to sleep (§3.5,
  §3.6), then sweeps once more and plans again from that sweep: if it
  put something in flight or brought a deadline within `spin_us`, the
  engine goes back to SWEEP. This closes the race with a writer that
  changed an input just before the announcement (§3.8).
- **SLEEP.** One wait, until the earliest of: the next deadline, the
  fallback (default 500 µs after the last sweep), or a readable
  descriptor (VMM doorbells, the BPF ring buffer). Then it sweeps and
  plans again; the announcement stays until it goes back to SWEEP
  (§3.8).

With `TPAUSE` or `WFET`, a wait shorter than `spin_us` stays in
`pause_cycles`, as today.

### 3.3 Deadlines

`poll_once` already compares the clock with every time it acts on. Each
such comparison also feeds `next_deadline_tsc`, the earliest time at
which a later sweep would act with no input changed:

- per `Revoking` core: `deadline_tsc`, then the next re-signal, then
  `first_signal_tsc + FORCE_HANDOFF_US`;
- per orphaned donor and unwoken recipient: the next re-signal;
- per woken vCPU not yet long: `since_tsc + WOKEN_DEMAND_US`;
- per woken grant: `granted + WOKEN_GRANT_HOLD_US`, or
  `TIMER_GRANT_HOLD_US` for a VM that parks in the VMM;
- per VM that parks in the VMM: each `park_timer_deadline_tsc` and,
  with no core, `next_timer_tsc`; with a core and a free parked vCPU,
  `VCPU_ROTATION_US` after its longest-held core was assigned;
- per VM that can't take a core yet: its `floor_preempt_tsc +
  FLOOR_PREEMPT_INTERVAL_US`, its `share_gain_tsc +
  SHARE_ROTATION_US`, the `SPARE_CORE_TENURE_US` of the cores it would
  take.

`poll_once` keeps no allocation, lock or syscall. Only a time still
ahead counts. A time already passed was acted on in this sweep, or
waits on an input: a zero-core VM whose timer is due but that can't
take a core yet waits for a donor, and counting its timer would keep
the engine in SWEEP for as long as it waits.

A revocation that phase 3 starts notes its own deadline, since phase 2
ran before it existed. Everything else phase 3 starts (an assignment,
a woken grant, a floor or share timestamp) puts a handoff in flight,
so the next sweep follows without a pause and notes it.

Urgency is not a deadline. A VM's urgency grows with its `head_wait`,
which moves continuously, but it only orders VMs that want cores at
the same sweep, and only a zero-core wakeup compares it with a donor's;
the fallback sweep covers that.

A missed deadline only delays an action until the fallback sweep. A
test (§7, A1) checks that none is missed.

### 3.4 The fallback sweep

The engine never sleeps longer than `fallback_us` (default 500 µs)
past its last sweep. That bounds the delay for everything no event
covers. Guest telemetry is the main input left: the guest agent
reports every 50 ms by default and 1 ms at its fastest, so 500 µs adds
1% to the agent's default delay and up to half of its fastest one.

The default was 50 µs until A5. At 50 µs the engine sweeps 20,000
times a second whether anything happens or not; on bare metal the
fallback was 99% of its wake-ups and kept it busy 4% of the time with
the VMs idle, against a 2% target (V5). Once the doorbell and
`scx_pylon` cover the events, a longer fallback costs little:

| Fallback | `pylond` CPUs, idle / under load | Worst throughput against `poll` |
|---|---|---|
| 50 µs | 0.17 / 0.20 | 99.5% |
| 500 µs | 0.03 / 0.05 | 99.7% |
| 1000 µs | 0.02 / 0.05 | 95.2% (`noisy`) |

1000 µs saves almost nothing more and loses throughput where vCPUs
wake often.

### 3.5 VMM doorbell

`pylond` creates an `eventfd` per VM, the **engine doorbell**, and
sends it to the VMM with its registration reply, attached (`SCM_RIGHTS`)
to the reply's first byte. A VMM that reads the reply with `recvmsg`
keeps it. One that reads it with `read`, as VMMs before this change do,
gets the reply alone: the kernel closes the descriptor for it. An older
`pylond` sends none. Either way the registration message itself doesn't
change, so every combination of versions registers. The engine adds
each VM's doorbell to its wait set.

`pylond` announces its sleep in the host page header: a new field
`engine_waiting` (`AtomicU32`, written by `pylond`, read by the VMM),
taking 4 of the header's 52 reserved bytes. After the VMM publishes a
vCPU state (`PARKED` or `RUNNING`), it issues a full fence, reads
`engine_waiting`, and writes the doorbell if it is set. That covers a
core given back, a vCPU that starts running without a core, a guest
timer published at a park, and the end of a park; a revocation's own
`PARKED` rings too, but the engine is in SWEEP then and has the flag
clear. `pylond` drains the doorbells after the wait. While the engine
sweeps, the VMM pays one load.

### 3.6 `scx_pylon` events

`scx_pylon` sets a `woken` bit when KVM wakes a parked vCPU with no
core. It gains:

- a `BPF_MAP_TYPE_RINGBUF` (one page), `pylon_engine_events`, and
- `pylon_engine`, a one-entry mmapable array holding `waiting`, which
  `pylond` maps and sets with the host pages' `engine_waiting`.

In `set_woken`, when a bit goes from 0 to 1 and `engine_waiting` is
set, it submits an 8-byte record (the VM slot and vCPU) with
`BPF_RB_FORCE_WAKEUP`. The fetch-and-or that sets the bit is a full
barrier, so the ordering of §3.8 holds. `pylond` adds the ring buffer's
epoll descriptor (libbpf's) to the engine's wait set and consumes the
records after the wait. A full ring drops the
record; the engine is already woken, and the sweep reads the masks
directly.

Without `scx_pylon` (`--no-scx`), there is no `woken` mask and nothing
to wake for.

### 3.7 Control plane

A registration, a VM leaving or a policy change is noticed by the
fallback sweep, within `fallback_us`. Each already takes milliseconds,
so no event is needed. The engine refreshes its wait set when it sees a
new VM snapshot.

### 3.8 Ordering

Both doorbells are an event count: the writer stores its input, then a
full fence, then reads `engine_waiting`; the engine stores
`engine_waiting`, then a full fence, then sweeps (ARM). Either the
writer sees `engine_waiting` and rings, or the engine's ARM sweep sees
the input. A spurious ring only costs a sweep.

`engine_waiting` is set in every host page (and, from A4, the BPF
control map) when the engine first plans a sleep, followed by the full
fence and one more sweep. It stays set while the engine alternates
between sleeps and single sweeps, and is cleared when the engine goes
back to SWEEP. So the extra sweep is paid only on leaving SWEEP, and a
state published while the engine is awake between sleeps costs one
extra wake-up at most. At most 64 VMs: a store each.

### 3.9 Waking quickly

A sleeping engine's CPU may enter a deep idle state, and the engine's
thread competes with whatever else runs there. `pylond`, in adaptive
mode only:

- **Limits the CPU's idle exit latency** through
  `/sys/devices/system/cpu/cpu<N>/power/pm_qos_resume_latency_us`
  (default 10 µs), restoring the old value on exit. On the aarch64
  reference host the deep state's exit latency is 133 µs (spec 07).
- **Runs the engine thread at `SCHED_FIFO`**, priority 1, so housekeeping
  on its CPU never delays it.
- **Sets its timer slack to 1 ns** (`PR_SET_TIMERSLACK`).
- **Waits with `epoll_pwait2`**, whose timeout is in nanoseconds.

The wake latency, from the deadline or event to the start of the
sweep, is measured (§6). If it is too long on a host, raising
`spin_us` trades CPU for it.

### 3.10 Lingering for latency-sensitive hosts

One wake-up often leads to another within microseconds: a round trip
between two threads of a guest wakes one vCPU, then, once it runs,
the other. Each wake-up the engine sleeps through costs the 9–10 µs
p50 of V3. `--engine-linger-us` keeps the engine sweeping for that
long after a handoff in flight or a wake-up by an event, so the next
one is seen at polling speed. Before it sleeps again, the engine drops
the `scx_pylon` records that came while it swept: it has acted on
them.

On bare metal, against `poll` in the same session (three runs each):

| `--engine-linger-us` | `noisy` mean period | `pylond` CPUs, `noisy` | Engine busy, `pipes` |
|---|---|---|---|
| `poll` | 1256 µs | 1.00 | 100% |
| 0 (default) | 1267 µs (+11) | 0.04–0.05 | 9.6% |
| 50 | 1255 µs (−1) | 0.14–0.22 | 9.4–9.8% |
| 200 | 1224 µs (−32) | 0.45 | 10.0–10.2% |

`pipes`' throughput doesn't change. The default stays 0: most hosts
gain more from the CPU. **A latency-sensitive host should run
`--engine-mode adaptive --engine-linger-us 200`**: round trips as
short as polling (shorter in this measurement, not yet explained) for
about half the engine CPU. At 50 µs the mean matches `poll`, but two
of three runs had a worse p99 (385–407 µs against 311–338 µs).

The period with `poll` itself moved by about 30 µs between sessions,
so only compare rows measured together.

This was measured on x86_64. On the aarch64 reference host (A6, §8),
`noisy`'s round trip is about 22 µs at p50 in every mode, and
lingering for 200 µs gained nothing: a mean period of 1143 µs against
1130 µs at 0 and 1132 µs with `poll`, for 0.28 CPUs instead of 0.03.

## 4. Component Changes

### 4.1 `pylond` (`pylon/pylond/src/engine.rs`, `main.rs`, `control.rs`)

- `poll_once` computes `next_deadline_tsc` and an `in_flight` flag.
- `run` gains the SWEEP / ARM / SLEEP loop of §3.2, with the wait set,
  the announcements and the drains. `poll` mode keeps today's loop
  unchanged.
- New options:
  - `--engine-mode poll|adaptive` (default `poll`);
  - `--engine-fallback-us` (default 500);
  - `--engine-spin-us` (default 20);
  - `--engine-linger-us` (default 0; §3.10);
  - `--engine-resume-latency-us` (default 10; 0 leaves it alone).
- Plane 1 creates each VM's doorbell and attaches it to the
  registration reply.

### 4.2 VMM (`vmm/src/pylon.rs`)

- Receives the doorbell with the registration reply, and drops it when
  the VM becomes unmanaged.
- Rings it as in §3.5, where it publishes `PARKED` and `RUNNING`.

### 4.3 ABI (`pylon/pylon-abi`)

- `PylonHostHeader` gains `engine_waiting: AtomicU32` from its reserved
  bytes. The host page version stays the same: `pylond` refuses a VMM
  whose host page version differs from its own, so a new version would
  keep old and new apart. A VMM that doesn't read the field never
  rings, and a `pylond` that doesn't write it never sleeps. The guest
  page and `PYLON_ABI_VERSION` don't change.
- The registration reply may carry a descriptor; the request doesn't
  change.

### 4.4 `scx_pylon`

- The ring buffer and `engine_waiting` of §3.6.

## 5. Compatibility

- **Older VMM, newer `pylond`.** The VMM never takes the doorbell: a
  core given back or an unassigned `RUNNING` is noticed by the fallback
  sweep, within `fallback_us` (500 µs). The VM works.
- **Newer VMM, older `pylond`.** No doorbell arrives and
  `engine_waiting` stays 0: the VMM never rings.
- **Older `scx_pylon`.** It can't be: `pylond` loads its own.
- **`poll` mode** is today's engine, and the default.

## 6. Points to Verify

- **V1. No missed deadline.** In a test, with no input changed, a sweep
  before `next_deadline_tsc` acts on nothing, and a sweep at it acts as
  polling would.
- **V2. Same decisions.** The same scripted inputs give the same
  assignments, revocations and signals in both modes (`pylond`'s unit
  tests with a fake clock).
- **V3. Wake latency.** On bare metal, the time from a deadline, a
  doorbell or a BPF record to the start of the sweep: p50 and p99.
  Target: p99 under 10 µs for deadlines with the resume latency
  limited. Measured by `pylon_engine_wake_latency_microseconds` for
  deadlines and `pylon_engine_event_latency_microseconds` for
  `scx_pylon` records, which carry `bpf_ktime_get_ns()`. A record
  wakes the engine thread through the kernel, which took 6–23 µs at
  p99 on both reference hosts (§8); it's measured and reported, not
  held to 10 µs. A doorbell takes the same path in the kernel (an
  `epoll` wake-up of the engine thread) and isn't timed.
- **V4. Cost.** The overcommit suite, `poll` against `adaptive`:
  - work per second within 1% on every scenario;
  - `noisy`'s p50 and p99 within 5%;
  - handoff, wake and park histograms unchanged.
- **V5. CPU given back.** The engine CPU's busy time in each scenario,
  and with VMs registered but idle. Target: under 10% under load, under
  2% idle.
- **V6. Untrusted guest.** A guest that parks and wakes as fast as it
  can makes the VMM ring at most once per transition, and the engine
  sweeps at most as often as it does today.

  **Holds.** The VMM rings only after it publishes `PARKED` or
  `RUNNING`. A parked vCPU publishes nothing until `pylond` writes its
  wake `eventfd`: its exits, and its guest asking to park again, ring
  nothing. So a guest rings at most twice per core `pylond` assigns
  it, plus once per vCPU at start (the VMM test
  `test_a_guest_parking_as_fast_as_it_can_rings_once_per_state`: 1000
  park requests, each followed by 10 more while parked, ring 2000
  times). On the engine's side, a ring wakes at most one sweep, and
  each pass of the loop either pauses `SWEEP_INTERVAL_NS` as `poll`
  does or makes a `ppoll` call, which takes longer. So the engine can't
  sweep more often than `poll` mode. On bare metal, the load that
  wakes vCPUs most (`pipes`) swept 8.5–12.8 M times a run against
  110 M with `poll`.

New metrics, in both modes:

- `pylon_engine_busy_seconds_total`;
- `pylon_engine_wakeups_total{reason="deadline|fallback|doorbell|bpf"}`;
- `pylon_engine_wake_latency_microseconds` (histogram, adaptive only).

## 7. Implementation Steps

| Step | Scope | Done when |
|---|---|---|
| **A1** | `next_deadline_tsc` and `in_flight` from `poll_once`; the busy metric. Engine still polls. | V1 and V2 pass. |
| **A2** | `--engine-mode adaptive` with deadlines and the fallback only; §3.9. | The overcommit suite at a 50 µs fallback matches the measurement's 50 µs row; V5 measured. |
| **A3** | VMM doorbell and host page field (§3.5); Plane 1 changes by the fallback sweep (§3.7). | V6; the gives-back path wakes the engine in V3. |
| **A4** | `scx_pylon` ring buffer (§3.6). | Woken vCPUs wake the engine in V3. |
| **A5** | Bare-metal measurement on an x86_64 host, with its owner's approval. | V3 to V5 on x86_64; a decision on the default (§8). |
| **A6** | aarch64: `WFET` for short waits, the same wait set. | V3 and V5 on the aarch64 reference host. |

## 8. Choosing the Default

`adaptive` becomes the default when, on bare metal, V3 to V5 hold. It
should be measured again once #54 lands: shorter handoffs make the
notice delay a larger share of each one, and `spin_us` or the events of
§3.5 and §3.6 may need to cover more.

**After A5 (x86_64), `poll` stays the default** and `adaptive` is
opt-in, with a 500 µs fallback (§3.4). At 500 µs, on a 16-core host with
SMT and `scx_pylon`:

- V4: work per second is within 1% on every scenario. Handoff, wake
  and park are within a few µs at p50.
- V5: the engine is busy 0.6% of the time idle and 1–1.4% under load,
  9.4% under `pipes`.
- V3 misses: p99 is 12–28 µs late on deadlines and 14–23 µs
  from a `scx_pylon` record, against 10 µs.
- V4 misses on `noisy`'s round trip. Every run mixes round trips of
  about 85 µs and about 190 µs (p90 is 190–280 µs in all of them), and
  the p50 falls on whichever side holds just over half, so it flips
  between runs and can't be compared. The mean can: the round trip
  repeats every millisecond, and the number of samples in the 110 s
  window gives a mean period of 1227 µs with `poll`, 1254 µs at a
  50 µs fallback, 1258 µs at 500 µs and 1278 µs at 1000 µs. Adaptive
  adds about 30 µs to a round trip that wakes vCPUs two or three
  times, which fits the 9–10 µs p50 from a `scx_pylon` record to the
  sweep (V3). Lingering (§3.10) closes it, at a cost in CPU.

**After A6 (aarch64), the decision holds.** On a 20-core host without
SMT, with `scx_pylon`, `WFET` for short waits and the defaults (500 µs
fallback, no linger), the VMs on three performance cores and the
engine on a fourth, three runs each:

- V4: work per second is 99.5–101.5% of `poll`'s. Handoff, wake and
  park match at p50; at p99, wake is up to 50 µs slower on `barrier`
  and handoff 30 µs slower on `noisy`. `noisy`'s mean period is
  1130 µs against 1132 µs with `poll`, and its round trip is about
  22 µs at p50 in both modes, with no mix of fast and slow runs.
- V5: the engine uses 0.02–0.03 CPUs and is busy 0.3% of the time
  idle and 0.6–1.1% under load, `pipes` included.
- V3: deadlines are 3–4 µs late at p50 and 6–7 µs at p99, which meets
  the target. From a `scx_pylon` record to the sweep takes 3–4 µs at
  p50 and 6–21 µs at p99 (`pipes` 6, `noisy` 11, `independent`,
  `spinlock` and `barrier` 16–17, idle 21). Dropping the records the
  engine had already acted on (§3.10) brought this back from tens of
  µs; what remains is the kernel waking the engine thread, as on
  x86_64 (14–23 µs).

## 9. Alternatives Considered

- **A slower fixed sweep.** Simplest, and free today (§1). But it adds
  the whole interval to every reaction once handoffs are fast, and
  still uses 2% to 5% of a CPU.
- **`io_uring`.** See §1.
- **`UMONITOR`/`UMWAIT` or `WFE` on the inputs.** Watches one cache
  line; the inputs span every VM's pages and a BPF map. It also keeps
  the CPU in C0.
- **A doorbell the guest rings** (an `ioeventfd`). It would let guest
  demand wake the engine at once, but the guest is untrusted and its
  demand already arrives every 1 to 50 ms. Reconsider if `pv-pylon`
  starts reporting demand per scheduler event.
- **Sharing the engine's CPU with Plane 1.** Possible once the engine
  sleeps; out of scope here.

## 10. Open Questions

- **Q1.** Is 10 µs a resume latency the reference hosts honour, and what
  does it cost in power against a deeper state?
- **Q2.** After #54, does the default `linger_us` (§3.10) need to be
  above 0, because one handoff often leads to another?
- **Q3.** Should `fallback_us` follow the guest agent's interval, the
  fastest one any registered VM reports at?
- **Q4.** Does the engine CPU need `nohz_full` once the engine sleeps,
  or does the timer tick it brings back cost nothing that matters?
