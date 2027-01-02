# Specification 12: Snapshot and Restore of Pylon VMs

> **Status:** `DONE` (S1–S4; results in §9). The first part of #61:
> snapshot and restore of a VM with `--pylon` on the same host, which
> glidex's agent sandboxes need to fork Pylon VMs (glidex spec 33, D16;
> glidex#831). Live migration of a Pylon VM stays refused (§2).

## 1. Motivation

glidex forks a running VM to let an AI agent try several paths at once
(glidex `spec/33-agent-sandboxes.md`). A **checkpoint** pauses the VM,
takes a Cloud Hypervisor snapshot (`vm.snapshot`) and a snapshot of its
disks, and resumes it. Each **fork** is a new VM restored from that
snapshot (`vm.restore`) by a bare VMM started with only `--api-socket`,
with its devices and its Pylon `vm_id` rewritten in the snapshot's
`config.json`. glidex has built all of this, and plans to run sandboxes
as Pylon VMs, but a Pylon VM can't be checkpointed today:

- **The snapshot is refused.** The `pylon-kick` device fails its
  `snapshot` with "VMs with --pylon can't be snapshotted or migrated"
  (`vmm/src/pylon_kick.rs`), so `vm.snapshot` fails for every Pylon VM.
- **`--pylon` isn't in the saved configuration.** It is a process-wide
  command-line option: `vmm/src/config.rs` parses it into a global
  `PylonVmmState` and leaves it out of `VmConfig`. A snapshot's
  `config.json` has no `pylon` object, so glidex's rewrite of
  `pylon.vm_id` finds nothing (it was tested on a hand-written one), and
  a VMM started without `--pylon` restores a VM with no shared page, no
  `pylon-kick` device and no registration.
- **The shared page isn't in the memory snapshot.** It is mapped into
  the guest at `0xFEDF_0000` from a `memfd`, outside `GuestMemory`
  (`PylonVmmState::setup_gpa_mapping`), so the memory files don't hold
  it.
- **A VM with vCPUs parked in the VMM can't be paused, and trying stops
  it** (V1, measured). `CpuManager::pause` signals each vCPU thread and
  gives up after a second without an answer. A vCPU parked with
  `park=vmm` waits in `PylonVmmState::park_vcpu` on its wake `EventFd`
  through `EventFd::read`, whose `read_exact` retries a read that a
  signal interrupts, so the thread never sees the pause. The pause fails
  with "Timeout when waiting for signal to be acknowledged", and the
  vCPUs that did pause stay paused: the VM is still `Running`, so
  `vm.resume` is refused, and only killing the VMM ends it. glidex uses
  `park=vmm` on every host without `scx_pylon`, which is all of its
  hosts today.
- **A vCPU parked inside KVM is halted although the guest never halted
  it** (spec 08 §3.1, V2). Its saved `mp_state` is `HALTED`. A restored
  copy would wait for an interrupt, unmanaged, with nothing to end the
  park.
- **`pylond` refuses a second VMM with the same `vm_id`** while the
  first runs ("a running VMM already registered this vm_id",
  `pylon/pylond/src/control.rs`). A fork that kept its parent's id would
  run unmanaged.

## 2. Goals & Non-Goals

**Goals**
- `vm.pause` and `vm.resume` work on a Pylon VM whatever its vCPUs are
  doing, with either park mode.
- `vm.snapshot` of a paused Pylon VM succeeds, and the parent runs on
  unchanged after `vm.resume`.
- `vm.restore` of that snapshot, by a VMM started without `--pylon`,
  gives a Pylon VM that registers with `pylond` under the `vm_id` in the
  snapshot's `config.json`, next to its still-running parent, and is
  managed as after boot.
- Many forks of one snapshot run at once, each under its own `vm_id`.

**Non-goals**
- **Live migration** (`vm.send-migration`) of a Pylon VM. It stays
  refused, with its own error. It needs the destination's `pylond`, and
  counter scaling between unlike hosts (spec 07), and glidex's live
  migration leaves Pylon VMs out of its first version.
- **Restoring on another host.** It isn't refused: the design keeps no
  host-specific state (§3.5). But it is only tested on the same host
  here, as glidex's warm and cold forks are (glidex spec 33 §5.2, §5.4).
- **Keeping the parent's core assignment in a fork.** A fork starts
  with no cores and gets them from `pylond`, as a booting VM does.
- **Changing `--pylon` at restore** through `RestoreConfig`. glidex
  rewrites `config.json`; a field in `RestoreConfig` can come later.

## 3. Design

### 3.1 The Pylon configuration is part of the VM's configuration

`VmConfig` gains `pylon: Option<PylonConfig>`, serialized as a `pylon`
object with `PylonConfig`'s fields (`socket`, `gpa`,
`initial_active_vcpus`, `min_cores`, `max_cores`, `priority_weight`,
`vm_id`, `park`). That is the shape glidex's fork code already rewrites.

- The command line's `--pylon` fills it, as it fills the other options.
  Parsing no longer creates the global `PylonVmmState`.
- A missing `park` is chosen when the VM is created, from the
  hypervisor in use (`PylonPark::for_hypervisor`). The old default
  looked for `/dev/kvm` when the option was read; reading a `pylon`
  object on the HTTP thread then made a system call that the thread's
  seccomp filter kills the VMM for.
- The VMM creates the `PylonVmmState` from `VmConfig.pylon` when it
  creates the VM, for a boot and for a restore alike, before the memory
  manager maps the shared page. A VM without `pylon` has none, as today.
- `vm.create` over the API can then carry `pylon` too. That is a
  side effect, not a goal: it is tested only as far as a boot from it.
- A reboot in the same process keeps the state, as today
  (`registered`). It clears what belongs to the old guest: its heartbeat
  and runnable threads, which vCPUs are parked, and pending wakes. Each new
  vCPU thread gets its own park bound timer (spec 08 §3.6).
- **`gpa`** says where the page is (#59, spec 06 §4.2):
  - `null`, or no `gpa` field: in BAR2 of `pylon-kick`. Every VM that boots
    gets this, whatever its configuration says. It is always written out, as
    `null`, so that v0.0.13 refuses the configuration ("invalid type: null,
    expected u64") instead of mapping the page where the guest doesn't look.
  - a number: at that fixed address. Only a VM that v0.0.13 started has one.
    It keeps it through later snapshots and migrations, which v0.0.13 can
    still read, until it reboots.

### 3.2 Pausing with parked vCPUs

A park in the VMM answers the run loop's signals. The wake `EventFd`
is read once with `read(2)`, so a signal ends the wait. When the run
loop has a pause, a kill or an unacknowledged NMI to act on, the park
returns with the vCPU still `PARKED`. The loop acts on the signal as
usual: for a pause, it re-enters `KVM_RUN` with `immediate_exit` to
finish a pending MMIO or PIO exit, then waits for the resume. Before its
next `KVM_RUN` it goes on with the park (`continue_park_in_vmm`). The
vCPU doesn't leave the park: it has no core, and `pylond` still treats
it as parked. A wake that arrives during the pause stays in the
`EventFd` and ends the park after the resume.

A vCPU parked inside KVM already leaves `KVM_RUN` on the pause signal,
and the run loop pauses it before its next `KVM_RUN` (to verify, V1).

The pause leaves Pylon's state alone: `pylond` may still revoke or
assign during it, and the vCPUs act on that after the resume, as after
any late exit. The engine's timing doesn't need to know about pauses.

### 3.3 What the snapshot holds

The `pylon-kick` device saves:
- its PCI configuration and MSI-X state, as Cloud Hypervisor's other PCI
  devices do (`PciConfigurationState`, `MsixConfigState`), so that the
  guest driver's vectors survive;
- **the guest's page**: the 8,192 bytes of `PylonSharedPage` that the
  guest sees, as they are at the snapshot. That keeps the guest's own
  fields (`guest_heartbeat`, the telemetry, `in_critical_section`, a
  `PARKING` request) as the restored guest last wrote them.

It doesn't save the host page (`PylonHostPage`), which only the VMM and
`pylond` use: the restore builds it afresh.

The VM's configuration (§3.1) carries the rest. Device and vCPU counts
come from `cpus`, as at boot.

**Parked vCPUs are saved as running.** When the CPU manager saves a
vCPU that Pylon parked inside KVM (`parked_in_kvm`), it saves its
`mp_state` as `RUNNABLE`, not the `HALTED` that Pylon set. The guest
never halted it, so it resumes at the same instruction (spec 08 V2). The
running parent isn't changed: only the saved copy is. A vCPU parked in
the VMM is already `RUNNABLE` in KVM.

### 3.4 Restore

The restoring VMM creates the `PylonVmmState` from the restored
`VmConfig.pylon` (§3.1), with fresh `EventFd`s and a fresh `memfd`, and
then:
1. **What the guest wrote** is written back from the device's state
   into the fresh page (`restore_guest_page`): the telemetry, the
   heartbeat among it, and each vCPU's `in_critical_section`. Every
   other field stays as a new VM's: the header carries the restored
   configuration's `vm_id`, and no vCPU has a core or a revocation.
   Each vCPU's thread then tags it `park_on_boot` beyond
   `initial_active_vcpus` and publishes `RUNNING` when it starts, as at
   boot. A `PARKING` request pending at the snapshot is dropped: the
   thread's start would overwrite it anyway, and the guest asks again.
2. **The vCPUs start unmanaged and running**, as at boot (spec 10 §3.2):
   none is parked until the VM registers.
3. **The VM registers** with `pylond` through the session thread, as at
   boot. `pylond` sees a new VM and assigns cores by policy. It asks
   the VMM to park the vCPUs tagged `park_on_boot` once
   `guest_heartbeat` is non-zero (`park_booted_vcpus`), which the
   restored page already is, so a fork's extra vCPUs park soon after it
   registers, as after a `pylond` restart (spec 10 §3.4).

If the registration is refused, for example because the parent's
`vm_id` wasn't changed, the VM runs unmanaged, as any VM whose
registration fails, and the VMM logs `pylond`'s reason. glidex's fork
code changes the id (glidex spec 33, D18).

### 3.5 Counters and the host

Nothing saved depends on the host: the guest TSC offset is measured
again when each vCPU thread starts (`on_vcpu_thread_start`), and the
header's `tsc_khz` is never written (it stays unknown, as at boot). A
restore on another host with the same TSC rate needs nothing more. One with another rate
is spec 07's counter scaling, out of scope here (§2).

### 3.6 Live migration stays refused

Cloud Hypervisor's migration sends the same device snapshots, so
allowing the `pylon-kick` snapshot would let `vm.send-migration` start.
The VMM refuses `vm.send-migration` and `vm.receive-migration` for a VM
with `pylon` before anything is sent, with "VMs with --pylon can't be
migrated yet (pylon#61)".

## 4. Component Changes

### 4.1 VMM
- `vmm/src/vm_config.rs`, `vmm/src/config.rs`: `VmConfig.pylon`; `--pylon`
  parsed into it.
- `vmm/src/pylon.rs`: create the global state from `VmConfig.pylon` at VM
  creation (boot and restore); `park_vcpu` acknowledges a pause (§3.2);
  write back a saved guest page (§3.4).
- `vmm/src/pylon_kick.rs`: `snapshot` saves the configuration, MSI-X and
  the guest page; the device is created from a saved state at restore.
- `vmm/src/cpu.rs`: save a vCPU parked inside KVM as `RUNNABLE` (§3.3);
  hand the pause flags to `park_vcpu`.
- `vmm/src/lib.rs`: refuse migration for a Pylon VM (§3.6).

### 4.2 `pylond`, `scx_pylon` and the ABI
No change. A fork is a new VM to `pylond`. The ABI version stays 3.

### 4.3 glidex
No change beyond glidex#831's task: its fork code's `pylon.vm_id`
rewrite works once §3.1 is in, and its restore launches the bare VMM as
for Cloud Hypervisor.

## 5. Compatibility

- **Command line:** `--pylon` is unchanged. (#59 later removed its `gpa` key,
  which is now an error.)
- **Snapshots:** a snapshot of a Pylon VM taken by an older VMM can't
  exist (it was refused). A snapshot without `pylon` restores as a VM
  without Pylon, as today.
- **Older VMMs:** a VMM before this spec can't restore a Pylon VM's
  snapshot: it has no `pylon` field. That only matters when the VMM is
  downgraded between checkpoint and fork.

## 6. Points to Verify

- **V1** *Answered (2026-12-14):* on a bare-metal AMD EPYC 7282 host,
  one 4-vCPU VM with `initial_active_vcpus=1`, three vCPUs parked:
  - `park=vmm` on `main`: the pause failed after 1.1 s and left the VM
    stopped, as §1 says.
  - `park=kvm`: two pauses returned in about 20 ms, and both resumes
    worked.
  - `park=vmm` with S1: two pauses returned in 21–26 ms. After each
    resume, the three parked vCPUs were waiting on their wake `EventFd`
    again.
- **V2** That a vCPU saved as `RUNNABLE` resumes at the same instruction
  after a restore, on x86_64 and aarch64. *x86_64 answered (§9);
  aarch64 untested.*
- **V3** That a restored guest's `pylon-kick` driver keeps working:
  vectors, kicks and cooperative parks with `pv-pylon`. *Answered on
  x86_64 (§9.1).*
- **V4** That a fork registers next to its running parent, `pylond`
  parks its extra vCPUs, and the parent's handoffs don't change.
  *Answered (§9), except the parent's handoff figures, which weren't
  compared.*
- **V5** The cost of a checkpoint of a Pylon VM against a Cloud
  Hypervisor VM's (glidex spec 33 §0.1: 0.43 s for 2 GiB), and that a
  fork's parked vCPUs cost no CPU while it waits (glidex's O6).
  *Answered (§9).*
- **V6** That `vm.send-migration` is refused before anything is sent.
  *Answered (§9).*

## 7. Implementation Steps

One PR each:
1. **S1, pause.** §3.2, with a unit test of an interrupted park in the
   VMM, and V1 on a real host.
2. **S2, configuration.** §3.1: `VmConfig.pylon`, the state created at
   VM creation; no behaviour change for a boot.
3. **S3, snapshot and restore.** §3.3, §3.4, §3.6, with unit tests of
   the device's state and of the guest page's reset, and an end-to-end
   test: a Pylon VM with parked vCPUs checkpointed, restored three times
   under new ids next to it, all four registered (V2–V4, V6).
4. **S4, docs.** The book's *Status* and lifecycle notes, and the
   measurements of V5.

All four are done: S1 #159, S2 #160, S3 #161, S4 this spec's §9 and
the book. The end-to-end test of S3 was run by hand on the host (§9);
it needs a host with KVM and a guest image, which CI doesn't have.

## 8. Alternatives Considered

- **`--pylon` on the restoring VMM's command line** instead of a
  `VmConfig` field. Smaller, but the snapshot wouldn't describe the VM:
  a restore without the flag would silently drop Pylon, and glidex would
  have to pass the fork's id outside the snapshot it already rewrites.
- **Unparking every vCPU before the snapshot.** It would change the
  parent's state, cost it a round of wakes and parks for each
  checkpoint, and race with `pylond`. Saving the copy as running (§3.3)
  touches only the copy.
- **Saving the host page and the core assignment.** A fork can't keep
  its parent's cores, which the parent still holds, and `pylond` has no
  way to take a VM over with cores already assigned. Starting as a new
  VM reuses the boot and restart paths (spec 10).

## 9. Result (2026-12-15)

**Setup:** the bare-metal AMD EPYC 7282 host of V1, `pylond` on 3
managed CPUs (`scx_pylon` attached for `park=kvm`, `--no-scx` for
`park=vmm`). One 4-vCPU, 2 GiB Ubuntu guest with
`initial_active_vcpus=1`, so 3 vCPUs parked, running `count` on 4
threads. glidex's flow: pause, `vm.snapshot`, resume; then three forks,
each with its own disk copy and `pylon.vm_id` rewritten in
`config.json`, the memory file linked, restored by a VMM started with
only `--api-socket` (`vm.restore`, then `vm.resume`), next to the
parent.

| | `park=kvm` | `park=vmm` |
|---|---|---|
| Parent's pause, snapshot and resume (2.1 GiB memory file) | 1.43 s | 1.42 s |
| Each fork's restore and resume | 0.54–0.72 s | 0.52–0.53 s |
| Registered with `pylond` | the parent (10) and forks 21, 22, 23; none refused | same |
| Boot parks per fork | 3 | 3 |
| Guests over the next minute | all four progressing, no stall (V2) | the guests stall, as `park=vmm` guests do without `pv-pylon` (spec 08 §1) |
| `vm.send-migration` | refused before sending (V6) | same |

- **V2:** the parent's three vCPUs were parked inside KVM at the
  snapshot. The forks ran their four threads at once and logged no soft
  lockup or RCU stall.
- **V5, cost:** the checkpoint stalls the parent for about 1.4 s for a
  2 GiB guest that has touched all of its memory, against glidex's
  0.43 s for one that had touched 590 MiB; the time goes into writing
  the memory file. With idle guests and their extra vCPUs parked, each
  fork's VMM used 0.050–0.054 CPU over 30 s, and the parent's 0.056.
  Parked forks cost what an idle VM does.

### 9.1 V3: `pv-pylon` after a restore (2026-12-15)

The setup of §9 with `park=kvm`, `pylond --revoke-grace-us 200` (with
the default 8 µs, every x86 park is forced, #54), and a guest that loads
`pv-pylon` (built against its 7.0.0-38 kernel) before the agent. The
parent ran `pipes` on 4 threads alone, then was checkpointed and
restored twice next to itself, all three running `pipes`, so `pylond`
moved cores between them. `pv-pylon`'s counters are from its `stats`
file, and `pylond`'s from its metrics, 70 s after the restores:

| VM | `pv-pylon` kicks / parks | `pylond` cooperative / forced parks |
|---|---|---|
| Parent (10), at the checkpoint | 0 / 0 | 0 / 0 |
| Parent (10), after | 165 / 165 | 162 / 3 |
| Fork 1 (21) | 164 / 162 | 161 / 3 |
| Fork 2 (22) | 0 / 0 | 0 / 0 |

- The parent's driver had enabled its vectors but received no kick
  before the checkpoint, so fork 1's kicks reached its driver through
  vectors restored from the snapshot. Its cooperative parks match the
  parent's.
- `pylond` never revoked a core of fork 2, which held its one minimum
  core while the other two traded, so its driver wasn't exercised. It
  ran `pipes` without a stall, as did fork 1.
- aarch64 is untested, as for the rest of this spec.

