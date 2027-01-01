# Status and roadmap

This page says what works in Pylon today, what doesn't, and what is
planned. It reflects the `v0.0.14` release (see the [release
notes](release-notes.md)). Open work is tracked as GitHub issues on the
[`v0.0.15` milestone](https://github.com/CMKL-APEX/pylon/milestone/8).
The detailed tracker is
[`spec/05-implementation-status.md`](https://github.com/CMKL-APEX/pylon/blob/main/spec/05-implementation-status.md).

## What works

| Area | Status |
|---|---|
| Shared page | Created per VM, mapped into the guest as a BAR of the `pylon-kick` device, and shared with `pylond`. Layout checked at compile time. |
| `--pylon` option | Parsed and validated. VMs boot with only `initial_active_vcpus` running; the guest agent's first heartbeat parks the rest. |
| Registration | The VMM registers with `pylond`, passing the shared page and per-vCPU `eventfd`s, logs whether `pylond` accepted the VM, and keeps the connection open. A VM is removed when its VMM exits. When `pylond` exits, the VM runs unmanaged, and it registers again when `pylond` is back; a VM started before `pylond` registers once it appears. |
| Waking parked vCPUs | `pylond` wakes a parked vCPU when its VM has demand and a managed CPU is idle, or takes a core from another VM. |
| Taking back idle cores | When a vCPU parks on its own, `pylond` reclaims its core. |
| Forced revocation | When a donor misses its 8 µs deadline, `pylond` signals its vCPU thread, the VMM parks it, and the core moves. Repeated signals back off up to 1 ms. |
| Parking inside KVM | With `--pylon park=kvm`, the default on KVM hosts (x86_64 and aarch64), a parked vCPU halts inside KVM, so an interrupt (an IPI, a timer) wakes it. `scx_pylon` runs a woken vCPU only on its own VM's CPUs, and `pylond` gives a core to a VM whose vCPU stays woken. This removes the soft lockups of VMs that hold fewer cores than they have vCPUs. See [spec 08](https://github.com/CMKL-APEX/pylon/blob/main/spec/08-park-in-kvm.md). |
| Adaptive engine | With `--engine-mode adaptive` (opt-in, experimental), the engine sleeps between deadlines and is woken by the VMM and `scx_pylon`: `pylond` uses about 0.02–0.05 CPUs instead of a whole one, at the same work per second on bare metal ([spec 11](https://github.com/CMKL-APEX/pylon/blob/main/spec/11-adaptive-engine.md)). `poll` stays the default. |
| Snapshot, restore and live migration | A VM with `--pylon` can be paused with parked vCPUs, snapshotted and restored; the snapshot keeps the Pylon configuration, and a restored copy registers with `pylond` under the `vm_id` in its `config.json` ([spec 12](https://github.com/CMKL-APEX/pylon/blob/main/spec/12-snapshot-restore.md)). Live migration moves the VM's registration to the destination's `pylond`, and fails if the destination can't register it ([spec 13](https://github.com/CMKL-APEX/pylon/blob/main/spec/13-live-migration.md)). |
| Arbitration | Demand evaluation, urgency ordering and donor selection run every tick (see [The arbitration engine](developer-guide/arbitration.md)). Two VMs that both want every core split an odd core by moving it every 10 ms. |
| Runtime policy | `min_cores`, `max_cores` and `priority_weight` can be changed over the control socket. `min_cores` is a floor under demand: an idle VM holds no cores. |
| Metering | Core-microseconds, cooperative yields, forced preemptions, handoffs without park, revocation-to-park latency and woken-vCPU time per VM, over the socket and as Prometheus metrics. |
| `scx_pylon` | Attaches to a `sched_ext` kernel and runs each managed CPU's assigned vCPU thread, keeps vCPU threads' SMT siblings apart, and shares a VM's CPUs with its woken vCPUs. `pylond` attaches it automatically when the kernel supports it. |
| Kick device and guest module | The `pylon-kick` PCI device delivers revocations to the guest as interrupts, and the `pv-pylon` guest module parks a revoked vCPU at a safe point and reports stranded work. |
| aarch64 hosts | `pylond`, `scx_pylon` and the VMM side build, run and have CI on aarch64. Real guests run end to end with `scx_pylon` and parking inside KVM, at the unmanaged guest's throughput ([spec 07](https://github.com/CMKL-APEX/pylon/blob/main/spec/07-aarch64-support.md) A-T8). `pylon-kick` delivers kicks through the GICv3 ITS, each to its own vCPU, and `pv-pylon` parks cooperatively in an aarch64 guest (A-T9). |

## What doesn't work yet

**Parking inside KVM has limits.** It is the default on x86_64 KVM
hosts (`--pylon park=kvm`), because it stops the stalls in unmodified
guests and costs no throughput, nested and on bare metal
([spec 08 §7.4](https://github.com/CMKL-APEX/pylon/blob/main/spec/08-park-in-kvm.md#74-p3-result-2026-11-09),
[§7.5](https://github.com/CMKL-APEX/pylon/blob/main/spec/08-park-in-kvm.md#75-bare-metal-result-2026-11-10)).
But:

- **It needs `scx_pylon`.** `pylond` without it rejects such a VM; use
  `park=vmm` there.
- **Wake latency has a tail of about 0.45 ms** when another VM is busy
  and two vCPUs of a VM share a core: a woken vCPU spins until KVM's
  pause-loop exit yields to the other. It was about 1.9 ms before
  `scx_pylon` honoured those yields
  ([#52](https://github.com/CMKL-APEX/pylon/issues/52)).

**Cooperative revocation, within the grace period.** The parts exist
(`pylon-kick` and `pv-pylon`), but:

- **Too slow for the grace period.** Under the real `pylond`, a guest
  takes 80–140 µs on average to park after a revocation, far more than
  `pylond`'s 8 µs grace period, so revocations end in a forced park.
  A longer grace makes them cooperative but gains no throughput, so the
  guest's yield has to get faster ([#74](https://github.com/CMKL-APEX/pylon/issues/74)).
  On the bare-metal x86_64 host, the kick takes 4–32 µs to reach the
  guest, and the guest then takes 16–64 µs to ask to park: kernel code
  runs that slowly on that host, in a guest or not ([spec 09 §9](https://github.com/CMKL-APEX/pylon/blob/main/spec/09-park-by-halt.md#9-h0-result-2026-11-14)).
  So forced parks stay the default, as in v0.0.8. This was measured on
  Zen 2 only, which needs some of the costliest x86 mitigations; newer
  x86 CPUs may do better and are still to be measured.
  On the aarch64 reference host, a cooperative park takes ≤ 32 µs at
  the median, which is faster but still 4× the grace period
  ([spec 07](https://github.com/CMKL-APEX/pylon/blob/main/spec/07-aarch64-support.md) A-T9).
- **Handoffs are slow on x86_64.** On bare metal, from a revocation
  request to the recipient vCPU running takes 100–126 µs at the median
  ([#53](https://github.com/CMKL-APEX/pylon/issues/53); see
  [Performance and benchmarks](developer-guide/benchmarks.md#handoff-latency-between-real-vms-measured-2026-11-13)),
  against a 3–6 µs target. After the fixes of
  [#54](https://github.com/CMKL-APEX/pylon/issues/54) the mean is 66–92
  µs. Each exit and system call costs 3–6 times as much on that host as
  on the aarch64 reference host, and the VMM doesn't park a vCPU while
  guest interrupts are off, which context-switching guests often have
  ([benchmarks](developer-guide/benchmarks.md#where-an-x86-handoff-goes-measured-2026-12)).
- **Overcommit costs loads that don't wait on each other.** Against
  upstream Cloud Hypervisor sharing the same CPUs, Pylon does 3.2 times
  the work at a spinning barrier, but 17–22% less with independent
  threads, a spinlock or pipes: a VM's extra vCPUs share its cores in
  100 µs turns, which help the barrier and cost the rest
  ([benchmarks](developer-guide/benchmarks.md#pylon-against-upstream-cloud-hypervisor-under-overcommit-measured-2026-11-15)).
  The rotation of an odd core between two busy VMs stopped at 1 to 2 in
  one benchmark run, and not in 10 runs since
  ([#113](https://github.com/CMKL-APEX/pylon/issues/113), closed as not
  reproduced).
- **No module, no cooperation.** A guest without `pv-pylon` never
  cooperates: every revocation ends in a forced park.

**Other gaps** (tracked as K1–K7 in the status tracker's
[known issues](https://github.com/CMKL-APEX/pylon/blob/main/spec/05-implementation-status.md#known-issues-other)):

- **Scale to zero.** Without parking inside KVM, a VM that holds no
  cores is woken when a timer it armed before its vCPUs parked comes
  due: the VMM reads each vCPU's timer as it parks it (on x86_64 the
  TSC-deadline timer, on aarch64 the EL1 virtual timer). Inside KVM,
  KVM fires the timer itself, and an arriving packet wakes the VM too: a
  VM with no core answered every ping ([spec 08](https://github.com/CMKL-APEX/pylon/blob/main/spec/08-park-in-kvm.md)
  §7.8). With `park=vmm`, packets don't wake a VM with no core, and its
  network goes silent: nothing on the host feeds the receive doorbell.
  That isn't planned ([#57](https://github.com/CMKL-APEX/pylon/issues/57)).
- **Timers with `park=vmm`.** When a VM holds a core, a due timer on one
  of its parked vCPUs is served only with a spare core: an idle one, or
  one that another VM has held for 1 s and doesn't want. Until there is
  one, or when the VM is at its `max_cores`, tasks sleeping on that vCPU
  don't wake ([#195](https://github.com/CMKL-APEX/pylon/issues/195)).
  When a VM holds no core, a due timer gets it one for at least 4 ms.
  Next to a busy VM, that serves sleeping tasks in many cases but not
  all: a vCPU that got the core may spin on one that is still parked
  ([#197](https://github.com/CMKL-APEX/pylon/issues/197)).
  Inside KVM, KVM fires the timer itself.
- **Critical sections.** Nothing writes `in_critical_section`, so donor
  selection can't avoid lock holders. This isn't planned: on aarch64,
  parking far fewer vCPUs inside critical sections gave no measurable
  gain ([#56](https://github.com/CMKL-APEX/pylon/issues/56),
  [spec 06 §4.7](https://github.com/CMKL-APEX/pylon/blob/main/spec/06-guest-kick-path.md)).
- **Counter scaling.** `pylond` converts the guest's counter values
  with the offset the VMM measures, assuming the guest counter runs at
  the host's rate. On x86_64, the VMM refuses to restore or receive a
  VM whose TSC rate differs from the host's by more than 250 ppm.
- **VMs from v0.0.13.** A VM that v0.0.13 started keeps its shared page
  at the fixed address `0xFEDF_0000` after an upgrade, until it reboots.
  A VM with the page in a BAR can't be restored on or migrated to
  v0.0.13 ([#59](https://github.com/CMKL-APEX/pylon/issues/59)).
- **Lifecycle.** Snapshot and restore have been tested on one host
  only ([spec 12](https://github.com/CMKL-APEX/pylon/blob/main/spec/12-snapshot-restore.md)).
  Live migration has also been tested between two aarch64 hosts; on
  x86_64 it has been tested on one host only, and with `park=kvm` only in a nested VM ([spec 13](https://github.com/CMKL-APEX/pylon/blob/main/spec/13-live-migration.md) §9). Resizing the vCPUs is refused with `--pylon`
  ([#60](https://github.com/CMKL-APEX/pylon/issues/60)).
  A `pylond` restart is handled: VMs run unmanaged while it is away,
  and register again when it is back.
- **PCI ID.** `pylon-kick` uses a provisional ID, `0x1AF4:0x10F0`, from
  QEMU's experimental range ([#64](https://github.com/CMKL-APEX/pylon/issues/64)).

## Roadmap

`v0.0.8` ([milestone](https://github.com/CMKL-APEX/pylon/milestone/1)) made parking inside KVM a `--pylon`
option, the default on KVM hosts, with ABI version 3 ([#51](https://github.com/CMKL-APEX/pylon/issues/51)).
`v0.0.9` ([milestone](https://github.com/CMKL-APEX/pylon/milestone/2)) synced with upstream Cloud Hypervisor v55.0
and fixed `scx_pylon` on large hosts and on 6.17 kernels.
`v0.0.10` ([milestone](https://github.com/CMKL-APEX/pylon/milestone/3)) put `pylond` in a slice of its own on 6.17 kernels.
`v0.0.11` ([milestone](https://github.com/CMKL-APEX/pylon/milestone/4)) added an opt-in adaptive engine that sleeps when idle ([#142](https://github.com/CMKL-APEX/pylon/issues/142)).
`v0.0.12` ([milestone](https://github.com/CMKL-APEX/pylon/milestone/5)) added snapshot and restore of Pylon VMs ([spec 12](https://github.com/CMKL-APEX/pylon/blob/main/spec/12-snapshot-restore.md)).
`v0.0.13` ([milestone](https://github.com/CMKL-APEX/pylon/milestone/6)) added live migration of Pylon VMs ([spec 13](https://github.com/CMKL-APEX/pylon/blob/main/spec/13-live-migration.md)) and the kick path on aarch64.
`v0.0.14` ([milestone](https://github.com/CMKL-APEX/pylon/milestone/7)) moved the shared page into a BAR of `pylon-kick` ([#59](https://github.com/CMKL-APEX/pylon/issues/59)) and fixed cores lost in a migration on one host ([#192](https://github.com/CMKL-APEX/pylon/issues/192)).
The next release is `v0.0.15` ([milestone](https://github.com/CMKL-APEX/pylon/milestone/8)):

| Work | Issues |
|---|---|
| Measure what ends parks on x86_64; cut the wake-latency tail that remains. | [#52](https://github.com/CMKL-APEX/pylon/issues/52) |
| Get a PCI ID. | [#64](https://github.com/CMKL-APEX/pylon/issues/64) |
| Stop a VM with no cores from trading cores nonstop with a busy VM, with `park=vmm`. | [#197](https://github.com/CMKL-APEX/pylon/issues/197) |

[Enhancements](developer-guide/enhancements.md) explains the design of
the cooperative path.
