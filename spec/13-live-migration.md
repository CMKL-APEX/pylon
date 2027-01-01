# Specification 13: Live Migration of Pylon VMs

> **Status:** `DONE` (M1–M3; results in §9). The rest of #61: live migration
> (`vm.send-migration` and `vm.receive-migration`) of a VM with
> `--pylon`, which spec 12 left refused (spec 12 §3.6).

## 1. Motivation

Spec 12 made a Pylon VM's state complete: the snapshot keeps the Pylon
configuration (`VmConfig.pylon`), `pylon-kick`'s PCI and MSI-X state and
the guest's part of the shared page, a pause works with parked vCPUs,
and a vCPU parked inside KVM is saved runnable. Live migration sends the
same configuration, device state and vCPU state, so most of what it
needs is there. Migration is still refused at both ends, before anything
is sent, because the rest isn't:

- **The receiving VMM never sets up Pylon.** `pylon::configure_for_vm`
  runs only in `Vm::new`. `vm_receive_config` creates the hypervisor VM
  and the `MemoryManager` itself, and `vm_receive_state` builds the VM
  with `Vm::new_from_memory_manager`. Without the refusal, the
  destination would have no shared page and no `pylon-kick` device, and
  wouldn't register with `pylond`.
- **Registration would come too early.** `setup_memory_region` registers
  the VM while the `MemoryManager` is created, which on the receive side
  is the config step, before any memory is copied. The destination's
  `pylond` would manage a VM with no vCPU threads and an empty page for
  the whole precopy.
- **A registration that fails leaves the VM unmanaged.** At boot that is
  the right answer: the VM runs, and registers when a `pylond` listens
  (spec 10). A migrated VM that lands unmanaged has lost its management
  where the source VM had it. The cases are a destination without
  `pylond`, one whose `pylond` runs without `scx_pylon` for a
  `park=kvm` VM, and a `vm_id` that is taken.
- **On one host, the `vm_id` is taken.** A local migration (a UNIX
  socket, or TCP to the same host) registers the destination with the
  `pylond` that the source is still registered with, under the same
  `vm_id`, which `pylond` refuses while the source's VMM runs.
- **The source keeps its registration.** It ends only when the source's
  VMM process exits, which it does after a successful migration, unless
  `preserve_source` keeps the source VM.
- **The guest's counter rate may change.** KVM sets the destination
  vCPUs' TSC rate to the source's (`KVM_SET_TSC_KHZ`) and scales the
  guest TSC when the hosts differ by more than its tolerance (250 ppm).
  `pylond` converts the guest's timer deadlines into host counter ticks
  with an offset only (spec 07 §3), so on such a host every deadline
  would be off by the rate difference.

## 2. Goals & Non-Goals

**Goals**
- `vm.send-migration` and `vm.receive-migration` work for a VM with
  `--pylon`, precopy and postcopy, over TCP and UNIX sockets, between
  hosts and on one host.
- The destination registers with its `pylond` once the VM's state is
  restored, under the same `vm_id`, and is managed as a restored VM is
  (spec 12 §3.4).
- A migration that would leave the VM unmanaged at the destination
  fails, and the source VM resumes, registered again with its `pylond`.
- A restore, by migration or from a snapshot, onto a host whose TSC rate
  differs is refused rather than mismanaged.

**Non-Goals**
- **Keeping the core assignment.** The destination starts with no cores,
  as a restored VM does. The source's cores are freed when it leaves.
- **Counter scaling between unlike hosts** (spec 07). This spec refuses
  them (§3.5).
- **Changing `--pylon` options on the way**, such as the socket path or
  `park`. The destination uses the source's configuration; a host whose
  `pylond` listens elsewhere, or can't take `park=kvm`, fails the
  migration (§3.2).
- **Reserving `min_cores`.** `pylond` has no admission control: a VM's
  `min_cores` is met as cores allow, at boot as after a migration.

## 3. Design

### 3.1 The receiving VMM sets up Pylon

`vm_receive_config` calls `pylon::configure_for_vm` with the received
configuration before it creates the `MemoryManager`, as `Vm::new` does,
and marks the state's registration as deferred. The `MemoryManager`'s
restore branch then maps the shared page (spec 12 §3.3) without
registering, and `Vm::new_from_memory_manager` creates `pylon-kick` from
its saved state, which restores the guest's page.

A VMM that receives a VM without `pylon` clears any Pylon state, as
`configure_for_vm` does for one.

### 3.2 The destination registers once the state is restored

`vm_receive_state` registers the VM after `Vm::new_from_memory_manager`
and `vm.restore` have succeeded, and before it answers the state
request. The registration runs on the `pylon-session` thread, as every
registration does; the receiving thread waits for its first outcome:

- **`pylond` accepts the VM:** the session thread keeps the session,
  and handles a later `pylond` restart as for any VM (spec 10).
- **`pylond` refuses it, or nothing listens at the socket:** the state
  request fails with the reason, so the source's migration fails and
  its VM resumes. A refusal because the `vm_id` is taken is retried for
  up to 2 s first (§3.4).
- **No answer:** retried as the session thread does (`MAX_RETRIES`),
  then the state request fails.

If the receive fails after the registration, the receiving VMM ends the
session before it drops the VM, so `pylond` frees the id at once.

### 3.3 The source leaves its `pylond` before sending its state

The source's VM is paused when it sends its final state. Just before
that, after the last snapshot, the source ends its `pylond` session:
the session thread closes the connection and waits, and the VM is
unmanaged (spec 10 §3.2: no vCPU parks, parked vCPUs are woken, which a
paused VM only sees on resume). `pylond` then frees its cores and its
`vm_id`.

- **The migration succeeds:** the source's VMM exits, as for any VM.
  With `preserve_source`, the source VM is kept and joins its `pylond`
  again; on one host the destination holds the `vm_id`, so the source
  is refused and runs unmanaged, as a fork with its parent's id does
  (spec 12 §3.4).
- **The migration fails or is cancelled before the VM moved:** the
  source joins its `pylond` again before it resumes, as after a `pylond`
  restart, and its vCPUs beyond `initial_active_vcpus` are parked again
  once the guest agent reports. On one host, a destination whose VMM
  hangs may still hold the `vm_id`. `pylond` then refuses the source,
  which runs unmanaged and tries again every 5 seconds until the
  destination's session closes (#199).
- **A postcopy migration fails after the VM moved:** the source's VM is
  shut down, as today.

### 3.4 `pylond` frees a `vm_id` when its session ends

`pylond` removes VMs whose session closed every second
(`VM_PRUNE_INTERVAL`), but refuses a registration while the earlier
VMM's process runs, whether or not its session is open. That made a
`vm_id` busy for up to a second after the source left, and for as long
as a `preserve_source` source's process runs. A registration is now
refused only while the earlier registration's session is open (or,
without a session, while its VMM runs). The destination's retry of a
taken `vm_id` (§3.2) covers an older `pylond`.

So on one host the destination's registration replaces the source's
before a prune removes it, and the engine never sees the `vm_id` leave.
Up to v0.0.13 it then kept the source's cores assigned to vCPUs of the
destination that it had never woken: a busy VM stayed at 0 cores, even
after a reboot, and so did a source that registered again after a failed
migration (#192). The engine now records which registration a core was
assigned to, and takes the core back once that registration is replaced.

### 3.5 The counter rate must match

On x86_64 with KVM, restoring a vCPU of a Pylon VM compares the saved
`tsc_khz` with the destination vCPU's default rate, which is the host's,
before `KVM_SET_TSC_KHZ`. A difference over 250 ppm fails the restore
with an error that names both rates. This applies to a snapshot restore
too, which spec 12 left untested across hosts. A saved state without
`tsc_khz` passes. aarch64 has nothing to compare: KVM doesn't scale the
virtual counter, whose rate is the platform's.

### 3.6 The refusal is lifted

`PYLON_MIGRATION_REFUSED` and both checks go.

## 4. Component Changes

### 4.1 VMM
- `vmm/src/pylon.rs`: deferred registration; `register_and_wait`, which
  starts the session thread and returns its first outcome; `leave` and
  `rejoin`, which end and restart the session; `check_counter_rate`.
- `vmm/src/pylon_session.rs`: a strict first attempt that reports its
  outcome instead of waiting for a new socket; a leave request that
  closes the session and waits until rejoin.
- `vmm/src/lib.rs`: §3.1 in `vm_receive_config`, §3.2 in
  `vm_receive_state` and the receive's error path, §3.3 in
  `send_migration` and `check_migration`, §3.6.
- `vmm/src/cpu.rs`: §3.5 in `Vcpu::restore`.

### 4.2 `pylond`
- `control.rs`: §3.4.

### 4.3 ABI, `scx_pylon`, guest side
No change. The ABI version stays 3.

## 5. Compatibility

- **Older destination VMM:** refuses to receive a Pylon VM, as today.
- **Older source VMM:** refuses to send one, as today.
- **The page's address (#59):** a VM from v0.0.13 is accepted and keeps its
  fixed address until it reboots (spec 12 §3.1). A VM with the page in BAR2
  can't go to v0.0.13: the destination refuses its configuration, and the
  source keeps running the VM.
- **Older `pylond` at either end:** works. A local migration waits up to
  a second for the old `pylond` to free the `vm_id` (§3.4).

## 6. Points to Verify

- **V1** A local migration of a VM with three vCPUs parked inside KVM
  and `pv-pylon`, over TCP and over a UNIX socket: the destination
  registers under the same `vm_id`, its extra vCPUs are parked again,
  and its driver keeps taking kicks and parking cooperatively.
- **V2** The same with `park=vmm`, and with postcopy.
- **V3** A migration whose destination can't register fails, and the
  source resumes and registers again.
- **V4** The source's downtime against a VM without `--pylon`.
- **V5** A migration between two hosts. *Needs two hosts with KVM.*

## 7. Implementation Steps

1. **M1, `pylond`.** §3.4, with a unit test.
2. **M2, VMM.** §3.1–3.3, §3.5, §3.6, with unit tests of the session's
   leave, rejoin and strict first attempt, and of the rate check; V1–V4
   on a bare-metal host.
3. **M3, docs.** The book's lifecycle notes, the user guide and the
   status page.

## 8. Alternatives Considered

- **A handover in `pylond`**, where the destination registers with a
  flag that replaces the source's registration. It keeps the source
  managed until the destination takes over, but needs a protocol change
  and a rule for who may take a VM over. The source is paused by then,
  so leaving first costs nothing.
- **Registering at the config step**, so a refusal fails the migration
  before memory is copied. The destination would be managed with no
  vCPUs during the whole precopy, and on one host it would collide with
  the running source.
- **Scaling counters instead of refusing** (spec 07). It needs the
  guest's rate in the shared page, which `pylond` would apply to every
  conversion. A refusal is enough until a fleet mixes TSC rates.
- **Overriding `--pylon` options in `vm.receive-migration`**, such as a
  different socket path. Not needed while hosts share a layout; it can
  be added to `VmReceiveMigrationData` later.

## 9. Result (2026-12-22)

### 9.1 aarch64: two DGX Spark hosts

**Setup:** two NVIDIA DGX Spark hosts (GB10, aarch64), spark-1 on
Linux 7.0.0-1019-nvidia and spark-2 on 7.0.0-1024-nvidia, on one LAN,
running `main` at `a1d00ba5f`. On each host `pylond` managed CPUs 5–7
(Cortex-X925) with its engine on CPU 8, `scx_pylon` attached and
`--revoke-grace-us 200`. The guests had 4 vCPUs and 1 GiB, ran the
host's kernel from an initramfs that loads `pv-pylon` and the guest
agent, and ran 4 threads of 5 ms bursts and 5 ms sleeps, with
`park=kvm`, `initial_active_vcpus=1` and `max_cores=3`. The migrated VM
(`vm_id` 1) always ran next to a second Pylon VM on the same host, and
was migrated 40 s after it booted.

| | Run | Result |
|---|---|---|
| V1 | One host, UNIX socket | The receive finished 0.22 s after `send-migration`. The destination registered as VM 1 at once and its extra vCPUs were parked again. In its first 5 s it parked 489 times cooperatively and 6 times by force, against 3,711 and 23 in the source's 40 s. |
| V1 | One host, TCP | The same, in 0.14 s. |
| V2 | One host, postcopy, UNIX socket | The same, in 0.02 s. |
| V2 | `park=vmm` | Not run. |
| V3 | One host, a destination that can't see `pylond`'s socket (its own mount namespace) | The receive failed with "Failed to connect to pylond: the socket doesn't exist", the source joined its `pylond` again within 10 ms, and its guest ran to the end. |
| V4 | Downtime | Not measured. |
| V5 | spark-2 to spark-1 and back, TCP | Each way succeeded, in 11.1 s and 9.6 s from `send-migration` to the source VMM's exit. Each `pylond` registered VM 1 as soon as the other host's source left, and parked its extra vCPUs. On spark-1, over 43 s, it parked 3,958 times cooperatively and 5 times by force; back on spark-2, 454 and 4 in its first 5 s. |

- **`pv-pylon` keeps working after each move.** The destination hands
  its `pylon-kick` `irqfd`s to `pylond` in its registration. In V5 the
  guest's kick vectors each interrupted only their own vCPU, and none
  was forwarded. Its 11,565 kicks equal what its two neighbours took
  together (6,487 on spark-2 and 5,088 on spark-1, each competing only
  while VM 1 was on its host).
- **V3 waited 1 s before #177.** The failed destination left a session
  it never had, and warned that the VM "didn't leave pylond within 1s".
- **Both hosts' KVMs kept MIDR `0x410fd871`** (a Cortex-A725 boot CPU),
  so the restore of implementation ID registers that #166 skips wasn't
  exercised.
- **Not run on aarch64:** `park=vmm` and V4.
- **These runs missed #192** (§3.4). Their load slept half the time, so
  the VM gave the source's cores back by itself.

### 9.2 x86_64: one AMD EPYC host

**Setup:** the bare-metal AMD EPYC 7282 host of spec 12 §9 (16 cores),
Linux 7.0.0-44-generic, counter rate 2,799,971 kHz, running `main` at
`d124654cd` (with #177). `pylond` managed CPUs 2–4, with its engine on
CPU 5 and `--revoke-grace-us 200`. Two 4-vCPU, 2 GiB VMs (10, migrated,
and 11), with `initial_active_vcpus=1`, `min_cores=1` and
`max_cores=3`, loaded `pv-pylon` and the guest agent and ran `pipes` on
4 threads. A 24-vCPU VM without `--pylon` ran on the host throughout.
Migrations were precopy over TCP to `127.0.0.1`.

| | Run | Result |
|---|---|---|
| V1, V2 | `park=kvm` | Not run. `pylond` refused to attach `scx_pylon` because a vCPU of the other VM has a core scheduling cookie and the kernel lacks the `sched_ext` core scheduling fixes (#15). See §9.3. |
| V2 | `park=vmm` | `send-migration` finished in 1.7 s with 11 ms of downtime. The destination registered as VM 10 with no refusal and its extra vCPUs were parked again. It parked 268 times cooperatively and once by force in its first 5 s, and 3,524 and once by 70 s, against 0 and 16 before. |
| V2 | Postcopy | Not run. See §9.3. |
| V3 | A destination whose `pylond` socket was moved away | The receive failed with "Failed to connect to pylond: the socket doesn't exist", in about 4 s, and the source kept running. It registered again once the socket was back. |
| V4 | Downtime, 2 GiB | 11 ms over 1.7 s for VM 10, against 8 ms over 0.9 s for the same VM without `--pylon`. |
| §3.5 | Counter rate | The same-host migration passed the check. A refusal needs a second host with another rate. |

- **The run doesn't show a healthy guest after a migration.** VM 10's
  load had started but printed no report before the migration, and none
  in the 70 s after it; `pv-pylon` had counted 1 kick by then. The
  reports for that time came out later, and show almost no work done
  from the load's 10th to its 70th second.
- **The guest recovered around V3**, when it left `pylond` for 5 s and
  so ran with no vCPU parked, which is probably what freed it. From
  then on its load progressed, and `pv-pylon` counted 3,720 kicks,
  3,718 parks and 1 forwarded kick.
- **Both guests logged soft lockups**, VM 11 without ever migrating.
  This fits the `park=vmm` IPI stall of spec 08 §1. §9.3 checks the
  guest's health with `park=kvm`.
- **V4 is one run of each VM**, and VM 10's guest was stalled during
  its own, so it may have dirtied less memory than a working guest.
- **Not run on this host:** `park=kvm` and postcopy, which §9.3 covers
  in a nested VM, and V5.

### 9.3 x86_64, nested: `park=kvm` and postcopy (2027-01-01)

**Setup:** the host was itself a VM (8 vCPUs, 16 GiB, Linux
7.0.0-38-generic) on an AMD EPYC 9124, with nested KVM and no other
VMs, so `scx_pylon` could attach. It ran `main` at `d1ce84b19` (with
#201). The rest is as in §9.2, with `park=kvm` and both VMs on one
host. Each row is one run. The load's rate is in thousands of `pipes`
rounds per second.

| | Run | Load before → after | Parks 70 s on (cooperative / forced) | Kicks, VM 10 / VM 11 |
|---|---|---|---|---|
| V1 | Precopy, UNIX socket | 88 → 87 | 6,470 / 38 | 8,024 / 8,044 |
| V1 | Precopy, TCP | 87 → 86 | 6,413 / 48 | 8,003 / 7,979 |
| V2 | Postcopy, UNIX socket | 86 → 74 | 7,173 / 99 | 8,906 / 8,711 |
| V2 | Postcopy, TCP | 87 → 74 | 7,803 / 134 | 9,529 / 9,350 |

- **The guest stays healthy after the move.** In every run its load
  went on at once, and neither guest logged a soft lockup or an RCU
  stall. The destination registered as VM 10 with no refusal.
- **`pv-pylon` keeps working.** No kick was forwarded, and VM 10 took
  about as many as VM 11, which never moved.
- **V3 passed in all four runs:** with `pylond`'s socket moved away, the
  migration failed with "Failed to connect to pylond: the socket
  doesn't exist", the VM kept running, and it registered again once the
  socket was back.
- **Postcopy leaves the guest slower, with or without Pylon.** Its load
  ran about 15% slower for the two minutes until V3. A VM without
  `--pylon` lost about 10% too. 90 s after the move, that VM had 112 MiB
  of its memory in huge pages, against 2,048 MiB after a precopy
  migration, which probably explains the loss.
- **The timings aren't bare metal's.** Precopy took 0.7–0.8 s with 9 ms
  of downtime, and postcopy's downtime was 13–19 ms.
- **Not run on x86_64:** `park=kvm` on bare metal, V5, and the refusal
  of a host with another counter rate (§3.5).
