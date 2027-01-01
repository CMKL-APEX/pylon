# Running a Pylon VM

A Pylon VM is an ordinary Cloud Hypervisor VM started with one more
option, `--pylon`. This page explains what to put in it and what
happens when the VM starts and stops. Every key is listed in
[The --pylon option](../reference/pylon-option.md).

## The option

```text
--pylon [socket=<path>,initial_active_vcpus=<n>,min_cores=<n>,max_cores=<n>,priority_weight=<n>,vm_id=<id>]
```

Every key is optional. A typical VM on a host running `pylond`:

```text
--cpus boot=8 \
--pylon socket=/run/pylon/pylond.sock,vm_id=17,initial_active_vcpus=2,min_cores=1,max_cores=8,priority_weight=200
```

## Choosing the numbers

**vCPUs.** Pylon manages `max(boot, max)` vCPUs from `--cpus`, and at
most 64. Every one of them gets a host thread at boot, and the guest
sees all of them online. Pylon then decides which of them actually run.
Give the VM as many vCPUs as it could ever use; the parked ones cost a
thread each and no CPU time.

**`initial_active_vcpus`** is how many vCPUs run from the start: vCPUs
`0` to `n-1`. The rest run during boot, so the guest can bring them
online, and are parked once the guest reports that it is up (its first
heartbeat); until then, or if no guest agent ever reports, they run. It
defaults to the `boot` count,
so without it every vCPU starts running. Keep at least `1`, because the
guest boots on vCPU 0.

**`min_cores` and `max_cores`** bound how many host CPUs `pylond` gives
the VM. `max_cores` defaults to the number of vCPUs. `min_cores`
defaults to `1`. When the VM has runnable work, `pylond` raises it to
`min_cores` first, before giving cores to VMs above their minimum.
`min_cores` is a floor under demand, not a reservation: a VM that
reports no runnable threads gets no cores, whatever its `min_cores`, so
an idle VM leaves its cores to others. Its first runnable thread brings
it back to `min_cores`.

**`priority_weight`** (default `100`) multiplies the VM's urgency.
Between two VMs whose oldest runnable thread has waited equally long,
the one with twice the weight wins. It's relative: only the ratio
between VMs matters.

**`vm_id`** names the VM to `pylond`. **Set it, and keep it unique on
the host.** It defaults to `1`. While a VM's VMM runs, `pylond`
rejects any other VM that registers with the same id, and logs it. The
rejected VM boots, but `pylond` never manages it.

The VMM keeps the VM's shared page in a sealed `memfd` with no path.
Earlier versions took a file path as `shm=<path>`; remove it from old
command lines, which the VMM now refuses.

The guest finds the page through the `pylon-kick` PCI device. Earlier
versions put it at a fixed address, set with `gpa=<addr>`; remove that
key too, which the VMM also refuses.

## What happens at boot

1. While parsing its options, the VMM creates and zeroes the shared
   page, writes the header (magic, ABI version, vCPU count, `vm_id`),
   and creates two `eventfd`s per vCPU.
2. While creating devices, the VMM adds the `pylon-kick` PCI device. The
   page appears in the guest when the firmware or the kernel places the
   device's BAR2.
3. If `socket` is given and exists, the VMM then registers the VM with
   `pylond`, passing the shared page and the `eventfd`s, and logs
   whether `pylond` accepted it. If the socket doesn't exist yet, the VM
   boots without registering; if connecting fails or `pylond` rejects
   the VM, the VMM logs a warning and boots anyway, unmanaged. **It
   doesn't retry**, so start `pylond` before the VMs.
4. Each vCPU thread records its host thread ID in its slot and enters
   the guest as `RUNNING`. vCPUs from `initial_active_vcpus` on are also
   tagged `park_on_boot`.
5. When the guest agent's first heartbeat arrives, `pylond` asks the
   VMM to park the tagged vCPUs. They park at once, and these parks
   don't count as yields.

From then on, `pylond` wakes parked vCPUs when the guest reports
demand and a managed CPU is free.

## Parking inside KVM

On a KVM host, x86_64 or aarch64, vCPUs park inside KVM by default (`--pylon
park=kvm`). A parked vCPU stays halted in KVM, so a timer or an IPI
wakes it. The VMM logs where its vCPUs park, at info level, when it
registers with `pylond`. This needs `pylond` with `scx_pylon`: without it, `pylond`
rejects the VM's registration. Use `park=vmm` to park in the VMM
instead, for example with a guest that runs `pv-pylon` on a host
without `scx_pylon`. See [The
--pylon option](../reference/pylon-option.md) and [The scx_pylon
dispatcher](../developer-guide/scx-pylon.md).

## What happens at shutdown

When the VM shuts down, the VMM wakes every parked vCPU thread so that
it can exit. The shared-page file is **not** removed. Delete it
yourself, or reuse the path for the same VM next time: the VMM zeroes
it at start.

`pylond` holds a pidfd for each VM's VMM. Within about a second of the
VMM exiting, it removes the VM's registration and frees the managed
CPUs the VM held. The VM's `vm_id` is then free for its next start.

## Snapshots and forks

A VM with `--pylon` can be paused, snapshotted and restored on the same
host ([spec 12](https://github.com/CMKL-APEX/pylon/blob/main/spec/12-snapshot-restore.md)):

- **The snapshot keeps the Pylon configuration** as a `pylon` object in
  its `config.json`, and the guest's part of the shared page in the
  `pylon-kick` device's state. A VMM started without `--pylon` restores
  it as a Pylon VM.
- **A restored VM registers with `pylond` as a new VM**, with no cores,
  under the `vm_id` in `config.json`. Its vCPUs run until it registers;
  then `pylond` parks those beyond `initial_active_vcpus`, as after a
  boot.
- **To run a copy next to the original, give it its own `vm_id`** in
  `config.json`. `pylond` refuses a second VM with an id that's already
  registered, and the copy then runs unmanaged.
- **Pausing works with parked vCPUs.** A vCPU parked in the VMM or inside
  KVM stays parked across the pause, and a vCPU parked inside KVM is
  saved runnable, so a restored copy doesn't wait for an interrupt.

On a bare-metal AMD EPYC host, pausing, snapshotting and resuming a
2 GiB VM with three vCPUs parked took 1.4 s, and each restore 0.5–0.7 s.
Restored copies whose guests were idle, with their extra vCPUs parked,
used about 0.05 CPU each, as much as the original.

## Live migration

A VM with `--pylon` can be live-migrated with `ch-remote send-migration`
and `receive-migration`, precopy or postcopy, to another host or on the
same host ([spec 13](https://github.com/CMKL-APEX/pylon/blob/main/spec/13-live-migration.md)):

- **The destination registers with the `pylond` at the socket path in
  the VM's configuration**, under the same `vm_id`, once the VM's state
  has arrived. It starts with no cores, as a restored VM does, and
  `pylond` parks its extra vCPUs again.
- **The source leaves its `pylond` just before it sends the VM's
  state**, while the VM is paused. `pylond` takes its cores back, and
  the `vm_id` is free for the destination, also on the same host.
- **A destination that can't register fails the migration**, and the
  source VM resumes and registers again. That happens when nothing
  listens at the socket path, when the `pylond` there runs without
  `scx_pylon` and the VM parks inside KVM, and when another VM holds
  the `vm_id` there.
- **On x86_64, both hosts need the same TSC rate.** The destination
  refuses a vCPU whose TSC rate differs from its own by more than 250
  ppm, because `pylond` couldn't place the guest's timer deadlines.
  Restoring a snapshot on such a host is refused the same way.
- **Prefer precopy for a guest that depends on huge pages.** Postcopy
  leaves most of the guest's memory in small pages at the destination:
  in one test, loads ran 10–15% slower afterwards, with or without
  `--pylon`.

## Things to avoid

- **Restoring a snapshot on another host, or migrating between x86_64
  hosts, without testing it.** Both should work as on one host. Live
  migration has been tested between two aarch64 hosts (DGX Spark);
  the rest only on one host.
- **vCPU hotplug** (`ch-remote resize` with `--cpus`). The VMM refuses
  it for a VM with `--pylon`: `pylond` learns a VM's vCPUs once, at
  registration. Boot the VM with all its vCPUs (`--cpus boot=N`) and let
  `pylond` park those it doesn't need; `initial_active_vcpus` sets how
  many run at boot.
