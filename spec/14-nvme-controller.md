# Specification 14: NVMe Controller

> **Status:** `DRAFT`. Nothing is built, and nothing here was tried with a
> guest. The trial of step N1 is done: its results are in §7. §7 lists what
> has to be shown first and §8 the steps. For
> glidex's NVMe disks (glidex `spec/40-nvme-disks.md`, milestones NV1 and
> NV2).

## 1. Motivation

Every disk a Pylon VM has is a virtio disk. Some guests can't use one: an
appliance image without virtio drivers, or software that looks for an NVMe
device. glidex wants to give such a VM some or all of its disks as NVMe
namespaces, on the disks it has now: files, LVM volumes, and hyperstor
volumes, which a VM reaches through a vhost-user-blk socket.

Pylon has no NVMe device, nor has Cloud Hypervisor. What it can do is
attach one that runs in another process, through `vfio-user`
(`docs/vfio-user.md`). That puts the device's state outside the VMM, where
a migration can't carry it (§9).

Most of what a controller needs is here:

- `pci`: the `PciDevice` trait, configuration space and MSI-X with its
  saved state. `vmm/src/pylon_kick.rs` is a device built on them alone,
  without virtio.
- `block`: `AsyncIo`, which reads and writes guest memory, for every image
  format.
- `virtio-devices/src/vhost_user`: a vhost-user front end that connects
  again after the back end restarts, hands it the requests it hadn't
  answered (`INFLIGHT_SHMFD`), and collects its dirty-page log.
- `vm-migration`: the pause, snapshot and dirty-log calls each device
  answers.

## 2. Goals & Non-Goals

**Goals**
- A Linux guest and the UEFI firmware use a disk as an NVMe namespace, and
  boot from it, with their own drivers.
- The disk is a file or block device, or a vhost-user-blk socket. A
  request's data moves between the guest's pages and the back end without a
  copy in the VMM.
- A VM has virtio disks, NVMe disks, or both.
- A restart of the vhost-user back end is a delay to the guest, as it is
  with a virtio disk: no lost write, and no older write after a newer one.
- Pause, snapshot, restore and live migration. The guest sees no reset.

**Non-goals**
- Being faster than virtio.
- More than one controller per VM, SR-IOV, zoned namespaces, NVMe over
  Fabrics, metadata and protection information.
- Adding, removing or resizing a namespace while the VM runs.
- Changing what `--disk` does without `bus=nvme`.
- Windows guests. Nothing rules them out, but they aren't tested.

## 3. Design

### 3.1 Configuration

```
--nvme serial=<20 characters>,num_queues=1
--disk path=root.raw,bus=nvme,uuid=<uuid>
--disk vhost_user=on,socket=<path>,bus=nvme,uuid=<uuid>
--disk path=data.raw
```

- `--disk` takes `bus=virtio|nvme` (`virtio` if absent) and, for `nvme`,
  `uuid=`. An NVMe disk without a `uuid` is refused: a guest has no other
  name for a namespace that outlives its order.
- The namespaces are the NVMe disks in the order of `--disk`, from 1. The
  VM has a controller only if it has such a disk.
- `--nvme` sets the one controller. `num_queues` is how many worker threads
  it has (§3.4), not how many queues the guest sees.
- Refused with `bus=nvme`: `serial=`, which belongs to the controller;
  the per-disk queue and rate-limit options, until they are built; and
  `iommu=on`.
- `VmConfig` has the same: `nvme`, and `bus` and `uuid` in `DiskConfig`.
  They are left out of the JSON when unset, so that the saved configuration
  of a VM without NVMe disks doesn't change.
- `vm.add-disk` with `bus=nvme`, and removing or resizing a namespace, are
  refused.

### 3.2 The device

- One PCI function of class 01.08.02. BAR0 holds the registers and the
  doorbells, and another BAR the MSI-X table, as in `pylon-kick`.
- PCI ID `1af4:10f1`, next to `pylon-kick`'s `1af4:10f0` in the range that
  QEMU's ID list leaves free for experiments. Drivers find a controller by
  its class, so the ID isn't part of what a guest relies on. It is one
  constant in the code, and #64 is where an ID of our own would come from.
- An admin queue, and as many I/O queue pairs as the VM has vCPUs at most
  (`max`, since vCPUs of a Pylon VM aren't plugged later), up to 64. Each
  has an MSI-X vector. Linux then gives each vCPU its own pair.
- Version 1.4, memory pages of 4 KiB, 512-byte blocks, queues of up to
  1,024 entries. A disk whose own block is larger is handled as
  `virtio-blk` handles it, or refused.
- **The largest request is 256 KiB** (`MDTS` 6). With an unaligned start it
  covers 65 pages, which fits the 128 segments that hyperstor's
  service takes in one request. 512 KiB could take 129.
- Scatter-gather lists aren't offered: only physical region pages (PRPs).
- Each namespace has its `uuid` in its identification descriptors, so that
  Linux makes `/dev/disk/by-id/nvme-uuid.<uuid>`.

**Commands.** Admin: create and delete queues, identify, get and set
features, get log page (error, health, firmware slot), abort,
asynchronous event request, and doorbell buffer config (§3.3). I/O: read,
write, flush, write zeroes, and dataset management (trim). Any other is
answered "invalid opcode".

- A range outside the namespace is refused before the back end sees it.
- **Forced unit access** is a write followed by a flush, before the answer.
- Write zeroes and trim are split to what the back end takes at a time
  (16 MiB with hyperstor).
- `Abort` is answered "not aborted". It is only ever a hint.
- A read-only disk is a write-protected namespace. Writes to it fail.

### 3.3 Doorbells

A doorbell is a register the guest writes the new end of a queue to. An
`ioeventfd` tells the VMM that it was written, but not the value, so it
isn't enough by itself.

- **First:** the write exits to the VMM. `write_bar` stores the value and
  wakes the worker. This always has to work, since the firmware knows
  nothing else.
- **Then:** *doorbell buffer config*, an optional command that Linux uses
  where a controller offers it. The guest also writes the value to a page
  of its memory, and rings the register only when the controller has asked
  for it. The register can then be an `ioeventfd`, and a busy queue causes
  no exits. The controller reads the value from the page, and after asking
  to be woken, reads it once more, or a wake-up could be lost.

### 3.4 Workers

- `num_queues` threads. I/O queue pair `q` belongs to worker
  `(q - 1) % num_queues`, and the admin queue to the first. A queue has one
  worker, so its state needs no lock.
- A worker has its own `AsyncIo` for each file, and its own virtqueue for
  each vhost-user disk. glidex gives each hyperstor disk one queue today,
  so it would start with one worker.
- A worker takes commands from its queues in turn, a bounded number from
  each. It posts completions as they come, and raises a queue's vector once
  for those it posted together.
- Each worker runs under a seccomp filter of its own, like a virtio device's.

### 3.5 Files

A command's pages become a `GuestMemoryTarget`, and the rest is what
`virtio-blk` does: direct I/O and its alignment, sparse files, formats,
image locks, and `sync_metadata` on a pause.

PRPs may start anywhere on a 4-byte boundary, where a virtio request's
buffers are usually whole sectors. What the block layer does with such a
buffer under direct I/O is V3. `hyperstor-vhost` takes such buffers (§7).

### 3.6 vhost-user disks

The controller is the vhost-user front end, and its virtqueues are its own,
not the guest's.

```
guest memory                     VMM                         hyperstor-vhost
 NVMe queues  ── doorbell ──▶  worker ── private virtqueue ──▶  service
 data pages   ◀──────────────────────────────────────────────▶  (same pages)
```

- **A private region** holds the rings, each request's 16-byte header and
  its status byte. It is a sealed `memfd` of the VMM, sent to the back end
  as one more region in the memory table, at an address above anything the
  guest can have. The guest can't read it or write it.
- A command becomes one descriptor chain: the header, the guest's pages,
  the status byte. Indirect descriptors keep a chain to one ring entry.
- The back end signals an `EventFd` of the worker, not the guest's vector:
  the worker has to turn the answer into an NVMe completion. That is a
  wake-up more per batch than `virtio-blk` has with the same back end.
- **Restart of the back end.** The rings and the in-flight record are the
  VMM's, so `VhostUserHandle::reinitialize` does what it does for a virtio
  disk: the back end runs again what it hadn't answered, from the same
  ring. The controller sends nothing twice itself.

This works with `hyperstor-vhost` as it is (V1, §7): it maps whatever
regions the table gives, finds rings by the front end's addresses, and
leaves out of its dirty log what lies past the end of the log.

### 3.7 When storage doesn't answer

This differs from `virtio-blk`, and it is the main thing a user has to know.

Linux puts no time limit on a virtio disk's requests, so
`hyperstor-vhost` can hold them through an outage, for up to an hour by
default, and the guest just waits. **Linux's NVMe driver gives up after 30
seconds** (`nvme_core.io_timeout`): it sends an abort, then resets the
controller, and in the end fails the request or removes the disk. A
filesystem then turns read-only. A controller can't ask for more time.

- The guide for guests says to set `nvme_core.io_timeout=4294967295`, and
  glidex sets it where it writes the kernel's arguments. The VMM can't see
  the guest's limit, so it neither refuses such a VM nor warns about it.
- **A reset must be safe.** When the guest disables the controller, pages
  it gave to a read may still be written by the back end. The controller
  reports itself stopped (`CSTS.RDY` 0) only when nothing can write them any
  more. `CAP.TO` gives it 127.5 seconds, the most there is. After that the
  guest gives the disk up, but its memory isn't written behind its back.
  - **Files:** when nothing is under way.
  - **vhost-user disks:** when the back end has answered `GET_VRING_BASE`
    for each ring, or its process is gone. Closing the connection isn't
    enough, as it has no answer: the back end may not have seen it yet.
    `hyperstor-vhost` answers within 35 seconds, even in an outage. It has
    to be one that leaves the memory alone from then on (V4).
- **After a reset the controller starts afresh:** it closes the connection,
  and opens a new one with empty rings and a new in-flight record. With the
  old record the back end would run the old requests again, into pages the
  guest has put to another use. The new connection may have to wait for
  writes the old one had sent, for about 30 seconds, so the controller
  reports itself ready (`CSTS.RDY` 1) only once it is up.
- A VM reset, and removing the VM's devices, stop the rings in the same way
  before the memory is used again.

### 3.8 Pause, snapshot and migration

- **Pause.** The workers stop taking commands and wait for those under way,
  up to 30 seconds, as `virtio-blk` waits for files. So no request is half
  done in the saved state. If the time runs out the pause fails, the
  workers go on, and a migration is given up with the VM on the source.
- **A completion may have nowhere to go.** The guest's completion queue can
  be full, and its vCPUs are already paused. Such completions are part of
  the saved state, as they are kept in memory while the VM runs.
- **Saved state:** the registers; each queue's address, size, head, tail
  and phase; features; the doorbell buffer's addresses; outstanding
  asynchronous event requests; completions not posted; PCI and MSI-X state;
  and for each vhost-user disk, the features agreed. The private region
  isn't saved: its rings are empty after a pause, and a restore makes new
  ones.
- **Dirty pages.** The workers write completions, the doorbell buffer and
  small answers through `GuestMemory`, and data read from files arrives by
  the block layer: both are tracked as they are for virtio. Pages the
  vhost-user back end writes come from its log, which covers guest memory
  only. The private region never appears in it.
- **The order on the destination** is a virtio disk's: connect, restore,
  then run. For hyperstor, the VM's volume moves as it does today; the
  controller knows nothing of it.
- A state from a VMM with a newer controller is refused, not guessed at.

### 3.9 Counters

`vm.counters` has an entry per namespace under its disk's id, with the
names virtio disks use. The id is the `--disk` entry's, so the numbering
across both buses is the one place in the list that glidex relies on.

## 4. Security

The guest is untrusted, and a back end is too (`docs/threat-model.md`).

- Every command is copied out of guest memory once, then checked and used
  from the copy.
- Queue addresses and sizes, page lists and lengths are checked. A page
  list has at most as many entries as the largest request needs, so a list
  that points at itself ends.
- Pages must be guest RAM. An address in a device's BAR, or in the private
  region, is refused.
- An answer from a back end is matched to a request under way; one that
  matches none, or has an impossible length, ends the connection.
- A guest that breaks a queue gets a fatal status (`CSTS.CFS`) on its own
  controller. The VMM doesn't panic.
- A fuzz target drives the registers, queues and commands over a memory the
  fuzzer fills, beside `fuzz/fuzz_targets/block.rs`.

## 5. Component Changes

| Where | Change |
|---|---|
| `pylon/nvme` (new crate) | The controller: registers, queues, commands, page lists, workers, state. No `vmm` types, so it is tested and fuzzed alone |
| `vmm/src/nvme.rs` (new) | Builds the device from the configuration and puts it on the PCI bus |
| `vmm/src/{config,vm_config,device_manager}.rs`, OpenAPI | Small hooks: `--nvme`, `bus=` and `uuid=`; the NVMe disks left out of the virtio ones; image locks and counters |
| `virtio-devices/src/vhost_user` | What the controller uses made public. No change in behaviour |
| `virtio-devices/src/seccomp_filters.rs` | The workers' filter |
| `fuzz/`, `docs/` | The target; a page for users, with §3.7 |

New code stays in new files, as `spec/00-architecture.md` §2 asks, so that
merges from upstream stay easy.

## 6. Compatibility

- A VM without an NVMe disk has the same devices, saved configuration and
  snapshot as now.
- A VMM without this controller must refuse a snapshot or migration that
  has one, rather than start the guest without its disks. Today's VMMs
  can't be changed, so glidex checks the release on both nodes (its spec 32,
  decision 29, does so for v0.0.13). V6 finds out what they do.
- No release has the controller before N5's migration tests pass.

## 7. Points to Verify

| # | Point | If not |
|---|---|---|
| V1 | `hyperstor-vhost` serves a ring in a region outside guest memory, and its dirty log is right | A change in hyperstor, or rings in guest memory the guest is told not to use |
| V2 | The firmware glidex pins boots from a namespace. Its sources have an NVMe driver | A firmware build of our own |
| V3 | Buffers that aren't whole sectors work with direct I/O | Copy those requests |
| V4 | After its connection closes, `hyperstor-vhost` writes no more guest memory for the requests it had | Keep the connection, and the memory mapped, until they end |
| V5 | A pause that fails on a device leaves the VM able to go on. The vCPUs are paused first, and the error comes after | Fix it: it concerns `virtio-blk` too |
| V6 | What v0.0.14 does with a configuration that has `nvme` | Nothing can be done there; the check in glidex matters more |
| V7 | Latency and CPU against `virtio-blk`, on a file and on hyperstor, with and without the doorbell buffer | Recorded, for the guide |

**Results of the trial (N1, 2027-01-02).** A front end with its rings,
headers and statuses in a region of its own ran against `hyperstor-vhost` in
hyperstor's CI, without a guest (hyperstor#848):

- **V1 holds.** Requests of 256 KiB were served, and the dirty log had the
  pages of a read's data and nothing of the private region. Requests held
  while the service was killed were run by the next one from the in-flight
  record, and each completed once.
- **V3 holds for `hyperstor-vhost`:** data at an offset of 4 bytes was
  written and read back right. For files it is still open.
- **V4 doesn't hold** (hyperstor#847). After an outage the service wrote a
  held read's data into guest memory, though the connection had closed. From
  its code, it would do so after `GET_VRING_BASE` too, when the 35 seconds
  ran out, and an old write could land after a newer one. The fix is in
  hyperstor#848. §3.7 relies on it: keeping the connection until the requests
  end, the other way, could take the hour that requests are held. So a VM
  needs a `hyperstor-vhost` with the fix before it gets an NVMe disk on
  hyperstor. The VMM can't tell; glidex has to check.

## 8. Implementation Steps

One pull request each, tested on its own.

| Step | What | Done when |
|---|---|---|
| **N1** | A trial of V1 and V4: a small front end with its ring in a region of its own, against a real `hyperstor-vhost` | Done: §3.6 stands, §3.7 is changed (§7) |
| **N2** | The crate: registers, admin commands, I/O queues over files, page lists, reset; unit tests and the fuzz target | Tests pass; an hour of fuzzing finds nothing |
| **N3** | `--nvme` and `bus=nvme` in the VMM | A Linux guest boots from a namespace through the firmware and through a kernel (V2), with a virtio disk beside it; `fio` with verification passes |
| **N4** | vhost-user disks, with the fix of hyperstor#847 | The same on hyperstor. A guest reset during an outage finds its memory unharmed. Four writers that read back what they wrote, while the service is restarted and killed over and over, lose nothing |
| **N5** | Pause, snapshot, restore and migration | That load through 40 moves between two hosts, with a few ms added to the storage network: no hang, no reset seen by the guest, no lost write |
| **N6** | The doorbell buffer, counters, the guide | V7 recorded |

The delay in N5 matters. On fast storage few requests are under way when a
VM pauses, and a fault there hardly shows: hyperstor#826 hung once in 106
moves without a delay, and in every run with one.

## 9. Alternatives Considered

- **A controller in another process, through `vfio-user`.** It exists, and
  would serve Cloud Hypervisor too. But the support is experimental, the
  state is outside the VMM, and hyperstor volumes would need a vhost-user
  front end there as well.
- **The guest's own queues given to the back end.** hyperstor would have to
  speak NVMe's queue format. It saves the wake-up of §3.6, and ties the two
  projects together.
- **Bounce buffers for every request.** A reset would be simple, as nothing
  outside the VMM would hold guest pages. It costs a copy for every byte.
- **Saving requests under way, and sending them again on the destination,**
  instead of waiting on a pause. No wait, but a write sent twice may land
  after a newer one unless the back end rules it out.

## 10. Settled Questions

Settled 2027-01-02. None is open.

- **Q1. Which PCI vendor and device ID?** One from the experimental range
  that `pylon-kick` uses (§3.2).
- **Q2. Should a VM be refused, or warned about, if its guest might still
  have the 30-second limit?** No (§3.7).
