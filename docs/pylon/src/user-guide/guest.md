# Inside the guest

Pylon needs no changes to the guest to boot it. Without a guest
component, though, `pylond` has no demand signal, and no heartbeat
tells it that the guest has booted. Every vCPU keeps running, and the
VM behaves like an ordinary one. This page
explains what the guest sees and how it reports demand.

## What the guest sees

- **All vCPUs are online.** A parked vCPU is still online in the guest.
  It just isn't scheduled on the host, the way a vCPU of an overcommitted
  host sometimes isn't. The guest's scheduler may put work on it; that
  work waits until `pylond` wakes the vCPU. A VM that [parks inside
  KVM](pylon-vms.md#parking-inside-kvm) is different: an interrupt sent
  to a parked vCPU wakes it, and it runs for a while without a core of
  its own.
- **The shared page**, 8 KiB at the start of BAR2 of the `pylon-kick`
  PCI device (`1af4:10f0`). It starts with the header: magic
  `0x5059_4C4F_4E56_4D31` (`"PYLONVM1"`), ABI version `3`, the number of
  vCPU slots and the VM's id. See [Shared-memory
  ABI](../developer-guide/shared-memory-abi.md) for the layout.

## Reporting demand: pylon-guest-agent

`pylon-guest-agent` is a small userspace daemon for Linux guests. It
maps the shared page through `/dev/pylon` when the `pv-pylon` module is
loaded, or from the `pylon-kick` device's BAR in sysfs otherwise. Every
interval (50 ms by default), it:

- writes the number of runnable threads, from the fourth field of
  `/proc/loadavg` (or `procs_running` in `/proc/stat`), to
  `runnable_threads`. Both count the agent itself, which is running
  while it reads them, so the agent subtracts 1: an idle guest reports
  0, and `pylond` can move all its cores to other VMs;
- increments `guest_heartbeat`, which also tells `pylond` that the guest
  has booted, so it parks the vCPUs beyond `initial_active_vcpus`;
- when there are more runnable threads than running vCPUs, records the
  guest counter (the TSC, or `CNTVCT_EL0` on aarch64) at which that
  started in `head_wait_tsc`, keeps it while
  threads still wait, and clears it once there are enough running
  vCPUs.

Build it on the host and copy it into the guest:

```bash
cargo build --release -p pylon-guest-agent
# in the guest, as root:
./pylon-guest-agent                       # run, sampling every 50 ms
./pylon-guest-agent --interval-us 10000   # sample every 10 ms
./pylon-guest-agent --status              # print the page and exit
```

It needs root. Without `pv-pylon`, it also needs sysfs mounted and a
guest kernel that isn't locked down (Secure Boot locks many
distributions' kernels). It pins itself to
guest CPU 0; pick another with `--cpu`, but only one of the
`initial_active_vcpus`, since an agent on a parked vCPU can't report
demand. All its options are in [Other
tools](../reference/tools.md#pylon-guest-agent).

**Upgrade the guest's agent before its VM boots on a VMM newer than
v0.0.13.** The agent from v0.0.13 looks for the page at its old fixed
address. Without `pv-pylon` it then exits with an invalid magic error
and the VM reports no demand; with the module, of any version, it works.
The new agent also works on a v0.0.13 VMM.

The agent only writes telemetry. It leaves vCPU states and revocation
requests alone: a userspace process can't stop a vCPU, so it can't
agree to park one. Older versions of the agent marked revoked vCPUs as
parked while they kept running; this version doesn't, and a mismatched
agent refuses to start against a version-2 page.

## Parking cooperatively: the pv-pylon module

A userspace process can't stop a vCPU, so the agent can't agree to give
a core back. `pv-pylon` is a Linux kernel module that can
(`pylon/guest/linux/`). It binds to the `pylon-kick` PCI device
(`1af4:10f0`, a provisional ID) that the VMM adds to every `--pylon` VM.

When `pylond` revokes a vCPU, the module parks it at the next safe
point: no spinlock held, preemption enabled. The vCPU then gives up its
core cooperatively, instead of being stopped by a signal once the grace
period runs out.

Build it against the guest kernel's headers, and load it as root:

```bash
make -C pylon/guest/linux KDIR=/lib/modules/<guest-kernel>/build
# in the guest:
insmod pv_pylon.ko
cat /sys/bus/pci/drivers/pv_pylon/*/stats
```

Start `pylon-guest-agent` after loading the module. It then maps the
page through `/dev/pylon`.

`stats` counts:
- the kicks received;
- kicks that arrived with nothing to do (`spurious`);
- kicks passed on to another CPU (`forwarded`);
- the parks;
- wakeups that found the revocation already handled (`stale`).

The module needs Linux 6.3 or later. It has been run on Ubuntu 6.8 and
7.0 guests on x86_64; aarch64 is untested.

## Limits

- **Demand is reported late.** The agent samples at a fixed interval,
  so demand reaches `pylond` milliseconds late, and Pylon's microsecond
  handoff needs it sooner.
- **No critical-section or preemption reporting.** `pv-pylon` doesn't
  report kernel critical sections, and there are no plans to
  ([#56](https://github.com/CMKL-APEX/pylon/issues/56)). It also doesn't
  make other vCPUs treat a parked vCPU as preempted, which needs a guest
  kernel change ([#188](https://github.com/CMKL-APEX/pylon/issues/188)).
- **The cooperative park is slow.** On the hosts tested so far it is
  slower than `pylond`'s 8 µs grace period. Until the latency work
  (S6), many revocations still end in a forced park.

[Enhancements](../developer-guide/enhancements.md) has the design.
