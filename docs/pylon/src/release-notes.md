# Release notes

## v0.0.14

Moves the shared page into the `pylon-kick` device, and fixes two
`pylond` bugs: a VM left without cores after a live migration on one
host, and a guest that hung with `park=vmm`.

### Changes since v0.0.13

- **The shared page is in a BAR of `pylon-kick`** ([#59](https://github.com/CMKL-APEX/pylon/issues/59),
  [#193](https://github.com/CMKL-APEX/pylon/pull/193)). It was at a fixed guest address, which every guest memory
  layout had to keep free. Now the guest places it like any other PCI
  resource. Without `pv-pylon`, the guest agent finds the device in
  sysfs. `--pylon gpa=` and the agent's `--gpa` are gone. See [The shared
  memory ABI](developer-guide/shared-memory-abi.md).
- **A VM gets cores again after a live migration on one host**
  ([#192](https://github.com/CMKL-APEX/pylon/issues/192), [#194](https://github.com/CMKL-APEX/pylon/pull/194)). `pylond` kept the source's cores assigned to
  vCPUs of the destination that it had never woken. A busy VM stayed at
  0 cores, even after a reboot, and so did a source whose migration
  failed. Tested on aarch64, and on x86_64 with `park=vmm`.
- **A due timer on a parked vCPU gets a spare core with `park=vmm`**
  ([#195](https://github.com/CMKL-APEX/pylon/issues/195), [#196](https://github.com/CMKL-APEX/pylon/pull/196)). While a VM held a core, tasks sleeping on its
  parked vCPUs might never wake, even with idle managed CPUs. On x86_64,
  the load that showed it hung in 10 of 24 runs before, and in none of
  24 now. `park=kvm`, the default on KVM, never had this problem.
- **`SHA256SUMS` lists every release file** ([#183](https://github.com/CMKL-APEX/pylon/pull/183)), not only
  `pylon-x86_64` and `pylond-x86_64`.
- **The overcommit benchmark notices when `scx_pylon` is disabled**
  partway through a run ([#129](https://github.com/CMKL-APEX/pylon/issues/129), [#186](https://github.com/CMKL-APEX/pylon/pull/186)), and leaves that run out of
  the comparison.
- **Measured, with no change to the code:**
  - a packet wakes a VM that holds no core with `park=kvm`, on x86_64
    and aarch64 ([#57](https://github.com/CMKL-APEX/pylon/issues/57), [#190](https://github.com/CMKL-APEX/pylon/pull/190), [#191](https://github.com/CMKL-APEX/pylon/pull/191));
  - reporting critical sections gave no measurable gain, so it isn't
    planned ([#56](https://github.com/CMKL-APEX/pylon/issues/56), [#189](https://github.com/CMKL-APEX/pylon/pull/189));
  - what ends a park inside KVM on x86_64 ([#52](https://github.com/CMKL-APEX/pylon/issues/52), [#185](https://github.com/CMKL-APEX/pylon/pull/185));
  - from the code, an interrupted vCPU run on MSHV returns cleanly
    ([#65](https://github.com/CMKL-APEX/pylon/issues/65), [#187](https://github.com/CMKL-APEX/pylon/pull/187)). Pylon hasn't been run on an MSHV host.

### Compatibility

The shared-page ABI version and the host page version are unchanged.

- **Upgrade the guest agent before its VM boots or reboots on this
  VMM**, if the guest doesn't load `pv-pylon`. v0.0.13's agent looks for
  the page at the old address, exits with an invalid magic error, and
  the VM reports no demand. With the module, of any version, it works.
  This release's agent also works on a v0.0.13 VMM.
- **Drop `gpa=` from `--pylon`** and `--gpa` from the agent's command
  line: both are now errors.
- **A VM that comes from v0.0.13**, by snapshot or migration, keeps its
  page at the old address until it reboots.
- **A VM started by this release can't go back to v0.0.13.** An older
  VMM refuses its snapshot or migration ("invalid type: null, expected
  u64"), and the source of a refused migration keeps running the VM.
- **Both `pylond` fixes need this release's `pylond`.** It also manages
  VMs of a v0.0.13 VMM.

### Known limits added

- **With `park=vmm`, a due timer waits for a spare core** while the VM
  holds a core: next to a busy VM, or at its `max_cores`, tasks sleeping
  on its parked vCPUs may not wake.
- **With `park=vmm` and `min_cores=0`**, a VM with sleeping tasks can
  trade cores nonstop with a busy VM ([#197](https://github.com/CMKL-APEX/pylon/issues/197)). `pylond` then uses most
  of a CPU, even in adaptive mode. This isn't new in this release.
- **A source may run unmanaged after a failed migration** if the
  destination's VMM hangs after registering: `pylond` refuses the
  source, which tries again only when `pylond` restarts. Seen on x86_64
  only with a VMM stopped on purpose. This isn't new in this release.
- **Firmware boot on aarch64, and aarch64 guests with 64 KiB pages,**
  haven't been tested with the page in the BAR.

The known limits of v0.0.13, v0.0.12, v0.0.11, v0.0.9 and v0.0.8 below
still apply, except that the overcommit benchmark now notices a disabled
`scx_pylon`.

## v0.0.13

Lets a VM with `--pylon` be live-migrated, makes the `pv-pylon` guest
module work on aarch64 hosts, and syncs with upstream Cloud
Hypervisor's `main` after v55.0.

### Changes since v0.0.12

- **Live migration of Pylon VMs** ([spec
  13](https://github.com/CMKL-APEX/pylon/blob/main/spec/13-live-migration.md),
  [#61](https://github.com/CMKL-APEX/pylon/issues/61); [#172](https://github.com/CMKL-APEX/pylon/pull/172) to [#175](https://github.com/CMKL-APEX/pylon/pull/175), [#177](https://github.com/CMKL-APEX/pylon/pull/177)). Before, both ends
  refused a VM with `--pylon`. Now:
  - **the source leaves its `pylond`** just before it sends the VM's
    state, while the VM is paused, so `pylond` takes its cores back and
    frees its `vm_id`;
  - **the destination registers with the `pylond` at the VM's socket
    path**, under the same `vm_id`, once the state has arrived, and
    `pylond` parks its extra vCPUs again;
  - **a destination that can't register fails the migration**, and the
    source resumes and registers again;
  - **on x86_64, both hosts need the same TSC rate.** A vCPU whose rate
    differs from the host's by more than 250 ppm is refused, on a
    snapshot restore too;
  - **`pylond` frees a `vm_id` as soon as its session closes**, instead
    of at its next prune.

  On two DGX Spark hosts (aarch64), a 1 GiB guest moved from one to the
  other and back in about 10 s each way over TCP, and `pv-pylon` kept
  parking cooperatively after each move. On a bare-metal AMD EPYC host,
  a 2 GiB guest with `park=vmm` was down for 11 ms, against 8 ms
  without `--pylon`, in one run of each; the `park=vmm` guest was
  stalled at the time, so this is only a rough comparison. See [Live
  migration](user-guide/pylon-vms.md#live-migration).
- **`pv-pylon` works on aarch64 hosts** ([#63](https://github.com/CMKL-APEX/pylon/issues/63), [#167](https://github.com/CMKL-APEX/pylon/pull/167)).
  `pylon-kick`'s MSI-X vectors reach the guest through the GICv3 ITS,
  one per vCPU. On a DGX Spark with a 200 µs grace, 92–95% of parks were
  cooperative, with a median request-to-park time of 32 µs or less.
- **`pylond` writes `pylon-kick`'s own `irqfd`s** ([#170](https://github.com/CMKL-APEX/pylon/pull/170)).
  Upstream removed the interrupt hooks `pylon-kick` used to route kicks
  to KVM. The VMM now hands `pylond` the device's MSI-X `irqfd`s with a
  new control socket request, `kicks`, and again after a reboot or a
  restore, so KVM still injects a kick from `pylond`'s write. See the
  [control socket reference](reference/control-socket.md).
- **aarch64 restores skip the implementation ID registers**
  ([#166](https://github.com/CMKL-APEX/pylon/pull/166)). KVM keeps MIDR_EL1, REVIDR_EL1 and AIDR_EL1 at its boot
  CPU's values and refuses others, so a restore or a migration to a
  host that booted on another core type of the same chip failed with
  `EINVAL`. The saved state still carries them.
- **Synced with upstream Cloud Hypervisor's `main`** after v55.0, up to
  `cd8bc0e18` ([#170](https://github.com/CMKL-APEX/pylon/pull/170), [#171](https://github.com/CMKL-APEX/pylon/pull/171)): 904 commits. The minimum Rust
  version is now 1.96.0. The VMM keeps upstream's version number,
  now 56.0.0.
- **`hypervisor` pulls in `arc-swap` only for MSHV on x86_64**
  ([#176](https://github.com/CMKL-APEX/pylon/pull/176)), which removes a build warning everywhere else.

### Compatibility

The shared-page ABI version, the host page version and the `--pylon`
options are unchanged, so v0.0.12's guest agent and `pv-pylon` work
with this release.

- **Upgrade `pylond` and the VMM together.** A v0.0.12 `pylond` drops
  this VMM's `kicks` request: the VMM warns, no kick reaches the guest,
  and every revocation of its VMs is forced.
- **Live migration needs this release's VMM at both ends.** An older
  VMM refuses to send or receive a VM with `--pylon`. An older `pylond`
  works at either end; on one host the destination waits up to a
  second for it to free the `vm_id`.
- **Building needs Rust 1.96.0** or later.

### Known limits added

- **Live migration on x86_64 has been tested with `park=vmm` only**, on
  one host. That guest was stalled before and after it moved, so a
  guest's health after a migration is unconfirmed on x86_64.
  `park=kvm` couldn't run on the test host, whose kernel
  lacks the `sched_ext` core scheduling fixes ([#15](https://github.com/CMKL-APEX/pylon/issues/15)) and which runs
  a VM with core scheduling. No migration between two x86_64 hosts has
  been run.
- **A migrated VM starts with no cores** at the destination, as a
  restored VM does, and its source's cores are freed when it leaves.
- **Snapshot restore on another host is untested.**

The known limits of v0.0.12, v0.0.11, v0.0.9 and v0.0.8 below still
apply, except that live migration is no longer refused.

## v0.0.12

Lets a VM with `--pylon` be paused, snapshotted and restored, which
Glidex's agent sandboxes need to fork a running VM, and makes `pylond`
hand over fewer cores before the donor parks on x86_64 hosts.

### Changes since v0.0.11

- **Snapshot and restore of Pylon VMs** ([spec
  12](https://github.com/CMKL-APEX/pylon/blob/main/spec/12-snapshot-restore.md),
  [#61](https://github.com/CMKL-APEX/pylon/issues/61);
  [#158](https://github.com/CMKL-APEX/pylon/pull/158) to
  [#163](https://github.com/CMKL-APEX/pylon/pull/163)). Before, the VMM
  refused to snapshot a VM with `--pylon`. Now:
  - **pausing works with parked vCPUs.** With `park=vmm`, a pause timed
    out after 1 s and left the VM running but unable to resume. A vCPU
    parked in the VMM now answers the pause and parks again on resume;
  - **the snapshot keeps the Pylon configuration** in `config.json` and
    the guest's view of the shared page and `pylon-kick` in the device
    state, so a VMM started without `--pylon` restores it as a Pylon VM;
  - **a restored VM registers with `pylond` as a new VM** under the
    `vm_id` in `config.json`. A copy that runs next to the original
    needs its own `vm_id`;
  - **the `pv-pylon` guest module keeps working in a copy.** On a
    bare-metal AMD EPYC host, a restored copy took kicks and parked
    cooperatively as often as the original.

  On that host, pausing, snapshotting and resuming a 2 GiB VM took
  1.4 s, and each restore 0.5–0.7 s. See [Snapshots and
  forks](user-guide/pylon-vms.md#snapshots-and-forks).
- **The Pylon configuration is part of the VM's configuration**
  ([#160](https://github.com/CMKL-APEX/pylon/pull/160)). `vm.create`
  takes a `pylon` object with the same fields as `--pylon`, and
  `vm.info` reports it. Missing fields take `--pylon`'s defaults. See
  [`--pylon` over the API](reference/pylon-option.md#over-the-api).
- **`scx_pylon` runs a revoked owner before woken vCPUs**
  ([#154](https://github.com/CMKL-APEX/pylon/pull/154)). While `pylond`
  revokes a core, the donor no longer waits for a woken vCPU's turn
  before it can park. On a bare-metal AMD EPYC host running pipe pairs,
  handoffs made before the donor parked fell from 75% to 57%.
- **x86_64 hosts can lower `--force-handoff-us`**
  ([#156](https://github.com/CMKL-APEX/pylon/pull/156),
  [#157](https://github.com/CMKL-APEX/pylon/pull/157)). The
  [troubleshooting guide](operator-guide/troubleshooting.md) explains
  when 20 µs instead of the default 50 µs shortens handoffs, and when it
  hurts. The default is unchanged. The [benchmarks
  page](developer-guide/benchmarks.md) breaks down where an x86_64
  handoff's time goes, which closes
  [#54](https://github.com/CMKL-APEX/pylon/issues/54).
- **`pylon_vm_park_latency_microseconds` counts only donors that parked
  before the handoff**, as its help text now says. The others are in
  `pylon_vm_handoffs_without_park_total`.

### Compatibility

The shared-page ABI version, the host page version and the `--pylon`
options are unchanged, so any mix of v0.0.11's and this release's
`pylond`, VMM and guest side works. `scx_pylon` is loaded by `pylond`,
so the two change together.

- **Snapshots** need this release's VMM to take and to restore. An
  older VMM can't snapshot a VM with `--pylon`.
- **The `pylon` field** in `vm.create`, `vm.info` and `config.json` is
  new. An older VMM ignores it, so a VM created through an older VMM's
  API with a `pylon` object runs unmanaged.

### Known limits added

- **Live migration is refused** for a VM with `--pylon`, on both the
  sending and the receiving side
  ([#61](https://github.com/CMKL-APEX/pylon/issues/61)).
- **Restore is tested on the same host only**, and on x86_64 only. A
  host with a different counter rate would break `pylond`'s scaling of
  the guest's counter values.
- **A restored VM starts with no cores** and is managed again only once
  it registers. Until then its vCPUs run unmanaged.

The known limits of v0.0.11, v0.0.9 and v0.0.8 below still apply.

## v0.0.11

Adds an opt-in adaptive mode for `pylond`'s engine, which sleeps when
it has nothing to do instead of keeping a CPU busy, and fixes a race
that could leave a vCPU parked on a core it had been given. The
default engine mode is still `poll`, so a host that doesn't set
`--engine-mode` runs as before.

### Changes since v0.0.10

- **`--engine-mode adaptive`** ([spec
  11](https://github.com/CMKL-APEX/pylon/blob/main/spec/11-adaptive-engine.md),
  [#142](https://github.com/CMKL-APEX/pylon/issues/142)). The engine
  sweeps while a handoff is in flight, and otherwise sleeps until its
  next deadline, at most `--engine-fallback-us` (500 µs) after the last
  sweep. The VMM wakes it by a doorbell when a vCPU runs or parks, and
  `scx_pylon` wakes it when it marks a parked vCPU woken. On bare
  metal, against `poll`:
  - work per second on every overcommit scenario is at most 1% below
    `poll`'s, on x86_64 and on aarch64;
  - `pylond` uses 0.02–0.05 CPUs instead of 1.00, and the engine is
    busy 0.3–1.4% of the time, or about 10% under the `pipes` load on
    x86_64.

  It is experimental; see the known limits below. The new options
  (`--engine-fallback-us`, `--engine-spin-us`, `--engine-linger-us`,
  `--engine-resume-latency-us`) are in the [`pylond`
  reference](reference/pylond.md), and the new metrics
  (`pylon_engine_busy_seconds_total`, `pylon_engine_sweeps_total`,
  `pylon_engine_sleep_seconds_total`, `pylon_engine_wakeups_total` and
  `pylon_engine_wake_latency_microseconds`) are in the [metrics
  reference](reference/metrics.md).
- **A vCPU that parked as it got its core no longer keeps it**
  ([#145](https://github.com/CMKL-APEX/pylon/pull/145)). If `pylond`
  gave a running vCPU a core just as the vCPU parked, the core stayed
  assigned to it and the vCPU was never woken. Now `pylond` takes the
  core back and wakes the vCPU at the next assignment. This affected
  `poll` mode too.
- **`pylond` stops in order on `SIGTERM` and `SIGINT`**
  ([#146](https://github.com/CMKL-APEX/pylon/pull/146)). Before,
  either signal ended it at once, without its normal shutdown.
- **The overcommit benchmark runs on aarch64 hosts**
  ([#150](https://github.com/CMKL-APEX/pylon/pull/150)).
- **`serde_json` 1.0.157** ([#153](https://github.com/CMKL-APEX/pylon/pull/153))
  fixes three advisories in 1.0.154 (RUSTSEC-2026-0649, -0650 and
  -0659), among them a stack overflow when parsing deeply nested
  input.

### Compatibility

The shared-page ABI version, the host page version and the `--pylon`
options are unchanged, so any mix of v0.0.10's and this release's
`pylond`, VMM and guest side works:

- **An older VMM with this `pylond`** doesn't take the engine's
  doorbell. In adaptive mode, the engine notices that VM's changes at
  the fallback sweep, within 500 µs.
- **This VMM with an older `pylond`** gets no doorbell and never rings
  it.

### Known limits added

- **Adaptive mode is opt-in** until its bare-metal results meet the
  targets in spec 11 §8. On x86_64, deadlines are 12–28 µs late at
  p99 against a 10 µs target, and the `noisy` load's round trip takes
  about 30 µs longer than with `poll`. A latency-sensitive host can add
  `--engine-linger-us 200`, which closes that gap for about half the
  engine's CPU.
- **A hostile guest flooding the doorbell** is covered by a unit test,
  not by a run on real hardware: the VMM rings at most twice per core
  `pylond` gives a vCPU, and a ring wakes at most one sweep.

The known limits of v0.0.9 and v0.0.8 below still apply.

## v0.0.10

A small release for 6.17 hosts. Nothing changes in the shared-page ABI,
the host page or the `--pylon` options, so `pylond`, the VMM and the
guest side from v0.0.9 work with this release.

### Changes since v0.0.9

- **Run `pylond` in a slice of its own on 6.17 kernels**
  ([#137](https://github.com/CMKL-APEX/pylon/issues/137),
  [#138](https://github.com/CMKL-APEX/pylon/pull/138)). On a 6.17
  kernel, with `pylond` under `system.slice`, its polling engine leaves
  every other thread on the engine CPU with no CPU time, kernel workers
  included. In a top-level slice of its own, such as
  `Slice=pylon.slice` in its unit, the other threads get their share,
  as on 6.8 and 7.0. The example unit in [Building and
  installing](operator-guide/installation.md) now sets it, and
  `pylond` warns at startup when it runs under `system.slice` on 6.17.
  It changes nothing else about how `pylond` runs.
- **CI uses Cloud Hypervisor's v7.2.8-20261125 guest kernels**
  ([#139](https://github.com/CMKL-APEX/pylon/pull/139)). Upstream
  replaced the files of the previous release, so their checksums no
  longer matched.

### Upgrading

- **On a 6.17 host,** add `Slice=pylon.slice` to the `[Service]`
  section of `pylond`'s unit before you upgrade, or `pylond` keeps
  starving its engine CPU. Other kernels don't need it.
- Otherwise, replace the binaries.

The known limits of v0.0.9 and v0.0.8 below still apply.

## v0.0.9

The same code as `v0.0.9-rc3`, with the Pylon components numbered
0.0.9. Nothing changes in the shared-page ABI, the host page or the
`--pylon` options, so `pylond`, the VMM and the guest side from v0.0.8
work with this release.

### Changes since v0.0.8

- **Synced with upstream Cloud Hypervisor v55.0**
  ([#118](https://github.com/CMKL-APEX/pylon/pull/118)). Upstream
  changes some VMM options of its own, such as the syntax for restore
  and receive-migration and some deprecated APIs; see upstream's v55.0
  release notes.
- **Kernels before 6.19 are guarded again** (rc3,
  [#132](https://github.com/CMKL-APEX/pylon/issues/132)). rc1 and rc2
  treated 6.12 to 6.18 as safe next to core scheduling
  ([#121](https://github.com/CMKL-APEX/pylon/pull/121)), but they have a
  related bug: a task that has exited can be scheduled again. On a 6.17
  host with core-scheduling cookies, rc2 crashed the kernel
  (`kernel BUG` in `do_task_dead`) and left it in soft lockups for hours.
  As in v0.0.8, `scx_pylon` attaches on such a kernel only with the
  guard, which needs the BPF LSM. **Don't run rc1 or rc2 with
  `scx_pylon` on a kernel before 6.19**: use `--no-scx`, or upgrade.
- **`scx_pylon` loads on 6.17**: its verifier rejected it as too large
  ([#123](https://github.com/CMKL-APEX/pylon/pull/123)).
- **Host tasks no longer wait while CPUs idle** under `scx_pylon`
  ([#125](https://github.com/CMKL-APEX/pylon/pull/125),
  [#128](https://github.com/CMKL-APEX/pylon/pull/128)). On a 256-CPU
  host, they waited for seconds and the load average climbed. Now:
  - A woken host task goes straight to the idle CPU it found, and idle
    CPUs are woken while host tasks queue.
  - Host tasks get a 3 ms slice instead of 20 ms.
  - With kernel core scheduling on, a CPU next to a task with a cookie
    isn't picked to run another task while a better one is idle.
  - On a 32-CPU host under a mixed load, no wakeup waits over 10 ms,
    as under the fair scheduler (681 per 30 s before).
- **GPU agentic-inference workload study** in
  [Performance and benchmarks](developer-guide/benchmarks.md)
  ([#115](https://github.com/CMKL-APEX/pylon/pull/115)).
- **The overcommit benchmark** stops `pylond` when it aborts, and
  refuses to run next to another `pylond`
  ([#119](https://github.com/CMKL-APEX/pylon/pull/119)).

### Known limits added

- **Host tasks on a large host with core scheduling on** still waited
  up to a few hundred milliseconds a handful of times per 30 s in
  testing on 6.17, before rc3 guarded it; under the fair scheduler, none
  wait over about 2 ms.
- **Loading `scx_pylon` on 6.17** logs one verifier
  `REG INVARIANTS VIOLATION` warning, which taints the kernel; 7.0 logs
  none.
- **The 3 ms host slice** costs a VM about 3% of its CPU time when host
  work competes for its managed CPUs (the overcommit suite's `noisy`
  load: 2.17 CPUs instead of 2.23).
- **The overcommit benchmark doesn't notice** when `scx_pylon` is
  disabled partway through a run
  ([#129](https://github.com/CMKL-APEX/pylon/issues/129)).

The known limits of v0.0.8 below still apply.

## v0.0.8

The first Pylon release. Pylon is a fork of Cloud Hypervisor; the VMM
keeps upstream's version number (55.0.0), and the Pylon components
(`pylond`, `scx_pylon`, `pylon-abi`, `pylon-guest-agent` and the
`pv-pylon` guest module) are numbered 0.0.8. The files of a release
are listed in [Building and
installing](operator-guide/installation.md#download-a-release).

### What's in it

- **`--pylon`**: a VM gets a shared page with `pylond`, boots with only
  `initial_active_vcpus` running, and parks the rest once the guest
  agent reports that it is up.
- **`pylond`**: arbitrates a set of host CPUs between Pylon VMs. It
  wakes parked vCPUs of VMs with demand, reclaims idle cores, and takes
  cores from other VMs by urgency and `priority_weight`, within each
  VM's `min_cores` and `max_cores`. A donor that doesn't park within
  8 µs is parked by force. Policy can be changed at run time over the
  control socket, and usage is exported as Prometheus metrics.
- **`scx_pylon`**: a `sched_ext` scheduler, built into `pylond`, that
  runs each managed CPU's assigned vCPU thread and keeps vCPU threads
  apart from their SMT siblings.
- **Guest side**: `pylon-guest-agent` reports the guest's demand, and
  the optional `pv-pylon` module with the `pylon-kick` device lets a
  guest park a vCPU at a safe point when asked.
- **aarch64**: `pylond`, `scx_pylon` and the VMM side build and run on
  aarch64 hosts.

See [Status and roadmap](status.md) for what works and what doesn't.

### Highlights of this release

- **vCPUs park inside KVM** by default on KVM hosts, x86_64 and aarch64
  (`--pylon park=kvm`, [#51](https://github.com/CMKL-APEX/pylon/issues/51)). A
  parked vCPU stays halted in KVM, so a timer or an IPI wakes it. This
  removes the soft lockups and RCU stalls of guests without `pv-pylon`
  that hold fewer cores than they have vCPUs, at no throughput cost,
  nested and on bare metal
  ([spec 08 §7.4–§7.5](https://github.com/CMKL-APEX/pylon/blob/main/spec/08-park-in-kvm.md#74-p3-result-2026-11-09)).
  `park=vmm` keeps the previous park, in the VMM.
- **aarch64 runs real guests end to end**, with `scx_pylon` attached and
  vCPUs parked inside KVM, after a fix to how a suspended aarch64 vCPU
  wakes ([#62](https://github.com/CMKL-APEX/pylon/issues/62)).
- **VMs survive a `pylond` restart**
  ([#60](https://github.com/CMKL-APEX/pylon/issues/60)). A VMM keeps its
  registration open; when `pylond` goes away, it wakes every parked vCPU
  and runs the VM unmanaged, and it registers again once a new `pylond`
  listens. A VM started before `pylond` registers once it appears
  ([Running pylond](operator-guide/pylond.md#start-order-and-restarts)).
- **Busy VMs share an odd core** ([#110](https://github.com/CMKL-APEX/pylon/pull/110)).
  When two VMs with equal weights both want every core, the core above
  an even split moves between them every 10 ms, instead of staying with
  the VM that took it first. A VM's vCPUs beyond its cores share them
  in 100 µs turns.
- **Measured against upstream Cloud Hypervisor under overcommit**
  ([#111](https://github.com/CMKL-APEX/pylon/pull/111)). With two
  4-vCPU VMs on three CPUs, Pylon does 3.2 times upstream's work at a
  spinning barrier, and cuts a ping-pong's p99 next to a busy VM from
  about 4.7 ms to 0.3 ms. Loads whose threads don't wait on each other
  do 17–22% less (see Known limits and
  [Performance and benchmarks](developer-guide/benchmarks.md#pylon-against-upstream-cloud-hypervisor-under-overcommit-measured-2026-11-15)).
- **`pylond` refuses a VM that parks inside KVM when `scx_pylon` isn't
  attached**, and the VMM now reads `pylond`'s reply: it logs whether
  the registration was accepted, and where its vCPUs park.
- **Core scheduling**: on kernels without the `sched_ext`
  core-scheduling fixes, where `pylond` makes the kernel refuse core
  scheduling ([#15](https://github.com/CMKL-APEX/pylon/issues/15)), a
  `--pylon` VM now runs without it and logs one warning, instead of
  failing to start. `scx_pylon` keeps its vCPU threads apart from their
  SMT siblings.
- **`min_cores` is a floor under demand**: a VM with runnable work is
  raised to `min_cores` first, and an idle VM holds no cores
  ([#58](https://github.com/CMKL-APEX/pylon/issues/58)).
- **The VMM keeps the shared page in a sealed `memfd`** instead of a
  file under `/dev/shm`, and `pylond` keeps the state it acts on in a
  host page the guest doesn't map. `--pylon shm=<path>` is gone.
- **The control socket is per user**: a VM's policy and stats are
  available only to the user that registered it, root, and `pylond`'s
  own user. Each connection has 5 seconds, and at most 64 are served at
  once. Give the socket to a group of the users your VMMs run as
  ([Running pylond](operator-guide/pylond.md#the-control-socket)).
- **`pylond` checks what a VM registers with**: the shared memory file
  must be a `memfd` whose size is sealed, and the kick and wake
  descriptors `eventfd`s. A VM whose `eventfd` write blocks is dropped.
- **`pv-pylon` checked against the real `pylond`**
  ([#55](https://github.com/CMKL-APEX/pylon/issues/55)): cooperative
  parks work end to end, but take longer than the grace period (see
  below).

### Requirements

- A Linux host with KVM, x86_64 or aarch64.
- For the default `park=kvm`: a kernel with `CONFIG_SCHED_CLASS_EXT`
  (6.12 or later), so that `pylond` can attach `scx_pylon`. On other
  kernels, start VMs with `--pylon ...,park=vmm`.
- The released `pylond` and `scx_pylon` need glibc 2.39 or later,
  `libelf`, `zlib` and `zstd`.

### Compatibility

- **Shared-page ABI version 3.** Parking inside KVM changed what two
  shared-page fields mean, so the ABI version is now 3. `pylond`, the
  VMM, `pylon-guest-agent` and `pv-pylon` from this release work
  together; builds from before #51 (version 2) refuse the page. Update
  all of them together.
- **Update the VMM and `pylond` together.** Besides the shared page, the
  VMM's shared memory now holds a host page with its own version (3),
  which `pylond` requires. The guest side is unaffected. The VMM also
  interrupts a vCPU with `SIGUSR2` instead of `SIGRTMIN` now, which
  `pylond` from `v0.0.8-rc3` and earlier refuses.
- **`--pylon shm=<path>`** is gone, and the VMM refuses a command line
  that has it: remove it. Every `--pylon` key is now optional.
- **`PYLON_PARK_IN_KVM`** is gone; use `--pylon park=kvm|vmm`.
- **Snapshot, restore and live migration** are refused for `--pylon`
  VMs.
- **`pylon-kick`'s PCI ID** (`0x1AF4:0x10F0`) is provisional and may
  change ([#64](https://github.com/CMKL-APEX/pylon/issues/64)).

### Known limits

- **Wake latency has a tail of about 0.45 ms** when another VM is busy
  (about 1.9 ms in `v0.0.8-rc1`), nested and on bare metal
  ([#52](https://github.com/CMKL-APEX/pylon/issues/52)).
- **Cooperative parks are too slow for the grace period**: a guest
  takes 80–140 µs to park after a revocation, against `pylond`'s 8 µs
  grace, so revocations end in a forced park
  ([#74](https://github.com/CMKL-APEX/pylon/issues/74)).
- **vCPU hotplug is refused** for VMs with `--pylon`
  ([#60](https://github.com/CMKL-APEX/pylon/issues/60)).
- **Overcommit costs loads that don't wait on each other 17–22%** of
  their work against upstream Cloud Hypervisor sharing the same CPUs:
  the 100 µs turns that win at a barrier cost them elsewhere. 1 ms turns
  cost under 3%, but give up most of the barrier's gain.
- **The odd core's rotation stopped once** at a 1 to 2 split, in 1 of
  15 benchmark runs. It didn't recur in 10 later runs, and the issue is
  closed until it does
  ([#113](https://github.com/CMKL-APEX/pylon/issues/113)).
- **A VM with no core isn't woken by arriving packets**
  ([#57](https://github.com/CMKL-APEX/pylon/issues/57)).

The next release, `v0.0.12`, is tracked on its
[milestone](https://github.com/CMKL-APEX/pylon/milestone/5).
