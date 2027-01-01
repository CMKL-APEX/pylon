// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

//! Layout of the Pylon shared page.
//!
//! Every `*_tsc` field and `tsc_khz` count *host counter ticks*, in the unit of
//! [`clock::read_counter`]: the TSC on x86_64 and `CNTVCT_EL0` on aarch64
//! (`spec/07-aarch64-support.md` §3). The names keep "tsc" so the layout and its users stay
//! unchanged.

#![no_std]

#[cfg(feature = "clock")]
pub mod clock;

use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

pub const MAX_VCPUS: usize = 64;
pub const PYLON_MAGIC: u64 = 0x5059_4C4F_4E56_4D31; // "PYLONVM1"
/// ABI version in `PylonHeader::version`.
///
/// Version 2 keeps version 1's layout and changes who may write which field
/// (`spec/06-guest-kick-path.md` §3): see the field docs of [`PylonVcpuSlot`].
/// `PylonVcpuSlot::park_timer_deadline_tsc` and `PylonVcpuSlot::guest_tsc_offset` use space
/// that was reserved (zero) before; a reader treats 0 in either as "not provided".
///
/// Version 3 keeps the layout and adds parking inside KVM (`spec/08-park-in-kvm.md` §4.4):
/// - A vCPU parked inside KVM stays `VCPU_STATE_PARKED` while an interrupt runs it without a
///   core; whether it runs comes from `scx_pylon`'s woken map, not from `state`.
/// - So the guest may find its running vCPU `PARKED`, and may write `PARKING` over it; the
///   VMM turns that back into `PARKED`.
/// - `park_timer_deadline_tsc` only orders vCPUs for a core: KVM fires the guest's timer.
pub const PYLON_ABI_VERSION: u32 = 3;

/// vCPU execution states in `PylonVcpuSlot::state`.
///
/// The vCPU has no core. Its thread is blocked in the VMM outside `KVM_RUN`, or, with
/// `park=kvm`, halted inside KVM, where an interrupt may run it without a core. Written by
/// the VMM.
pub const VCPU_STATE_PARKED: u8 = 0;
/// The vCPU runs guest code. Written by the VMM.
pub const VCPU_STATE_RUNNING: u8 = 1;
/// The guest asks to park this vCPU at its next exit. Written by the guest, for its own vCPU.
pub const VCPU_STATE_PARKING: u8 = 2;
/// Reserved. No longer written by `pylond`; a vCPU given a core stays `PARKED` until it wakes.
pub const VCPU_STATE_WAKING: u8 = 3;

/// Sentinel value indicating no physical CPU is assigned to a vCPU slot.
pub const PCPU_UNASSIGNED: u8 = u8::MAX;

/// Guest physical address where VMMs up to v0.0.13 map the shared page. Newer ones map it in
/// [`PYLON_KICK_PAGE_BAR`], except for a VM that came running from such a VMM.
pub const PYLON_DEFAULT_GPA: u64 = 0xFEDF_0000;

/// Total size in bytes of the Pylon shared memory region (2 * 4096B pages).
pub const PYLON_SHARED_PAGE_SIZE: usize = 8192;

/// PCI vendor ID of the `pylon-kick` device (`spec/06-guest-kick-path.md` §4.2).
///
/// Provisional: `1af4:10f0` lies in the range QEMU's PCI ID list leaves free for
/// experiments. It has to move to a device ID under a CMKL vendor ID before Pylon ships
/// (spec 06 Q1), so nothing else may hard-code it.
pub const PYLON_KICK_VENDOR_ID: u16 = 0x1AF4;
/// PCI device ID of the `pylon-kick` device. See [`PYLON_KICK_VENDOR_ID`].
pub const PYLON_KICK_DEVICE_ID: u16 = 0x10F0;

/// Size of `pylon-kick`'s register BAR (BAR0).
pub const PYLON_KICK_BAR0_SIZE: u64 = 0x1000;
/// BAR0, read-only: the low 32 bits of [`PYLON_MAGIC`]. A guest driver checks it before
/// binding, since the provisional device ID is shared with other experiments.
pub const PYLON_KICK_REG_MAGIC: u64 = 0x00;
/// BAR0, read-only: [`PYLON_ABI_VERSION`].
pub const PYLON_KICK_REG_ABI_VERSION: u64 = 0x04;
/// BAR0, read-only: `PylonHeader::num_vcpus`, which is also the number of MSI-X vectors.
pub const PYLON_KICK_REG_NUM_VCPUS: u64 = 0x08;
/// BAR0, read-only: low 32 bits of the shared page's guest physical address, which is 0 while
/// [`PYLON_KICK_PAGE_BAR`] isn't mapped.
pub const PYLON_KICK_REG_SHM_GPA_LO: u64 = 0x0C;
/// BAR0, read-only: high 32 bits of the shared page's guest physical address.
pub const PYLON_KICK_REG_SHM_GPA_HI: u64 = 0x10;
/// BAR0, write-only: the park doorbell. Any write exits the writing vCPU to the VMM, which
/// parks it if its slot is `VCPU_STATE_PARKING`. The value is the vCPU index, for tracing.
pub const PYLON_KICK_REG_PARK_DOORBELL: u64 = 0x40;

/// `pylon-kick`'s BAR that holds the shared page, in its first [`PYLON_SHARED_PAGE_SIZE`]
/// bytes. The rest is memory that Pylon doesn't use.
pub const PYLON_KICK_PAGE_BAR: usize = 2;
/// Size of [`PYLON_KICK_PAGE_BAR`]: a whole page for a guest with 64 KiB pages.
pub const PYLON_KICK_PAGE_BAR_SIZE: u64 = 0x1_0000;

/// Bytes of the shared page that nothing reads. They are atomics because the guest can write
/// every byte of the page while the host holds a reference to it.
pub type GuestBytes<const N: usize> = [AtomicU8; N];

/// Returns zeroed [`GuestBytes`].
#[inline]
pub const fn guest_bytes<const N: usize>() -> GuestBytes<N> {
    [const { AtomicU8::new(0) }; N]
}

/// Zeroes `bytes`.
#[inline]
pub fn clear_guest_bytes(bytes: &[AtomicU8]) {
    for byte in bytes {
        byte.store(0, Ordering::Relaxed);
    }
}

/// Cache Line 0: Header metadata written once by VMM at VM creation.
///
/// The fields are atomics because the guest can overwrite them at any time; a reader must not
/// assume they keep the values the VMM wrote.
#[repr(C, align(64))]
#[derive(Debug)]
pub struct PylonHeader {
    pub magic: AtomicU64,
    pub version: AtomicU32,
    pub num_vcpus: AtomicU32,
    pub vm_id: AtomicU64,
    /// Counter rate in kHz, or 0 if the writer doesn't know it. Informational only: the guest
    /// can write the page, so `pylond` ignores it and always uses the host counter rate it
    /// finds itself (measured on x86_64, `CNTFRQ_EL0` on aarch64).
    pub tsc_khz: AtomicU64,
    pub _reserved: GuestBytes<32>,
}

impl PylonHeader {
    /// Creates a new initialized `PylonHeader`.
    #[inline]
    pub const fn new(vm_id: u64, num_vcpus: u32, tsc_khz: u64) -> Self {
        Self {
            magic: AtomicU64::new(PYLON_MAGIC),
            version: AtomicU32::new(PYLON_ABI_VERSION),
            num_vcpus: AtomicU32::new(num_vcpus),
            vm_id: AtomicU64::new(vm_id),
            tsc_khz: AtomicU64::new(tsc_khz),
            _reserved: guest_bytes(),
        }
    }

    /// Returns `true` if the magic value, ABI version, and vCPU count are valid.
    #[inline]
    pub fn is_valid(&self) -> bool {
        let num_vcpus = self.num_vcpus.load(Ordering::Acquire);
        self.magic.load(Ordering::Acquire) == PYLON_MAGIC
            && self.version.load(Ordering::Acquire) == PYLON_ABI_VERSION
            && num_vcpus > 0
            && (num_vcpus as usize) <= MAX_VCPUS
    }
}

/// Cache Line 1: Guest -> Host Telemetry (Strictly written by Guest, Read-Only for Host).
#[repr(C, align(64))]
#[derive(Debug)]
pub struct PylonTelemetry {
    /// Total number of runnable threads (running + queued) inside the guest OS.
    pub runnable_threads: AtomicU32,
    /// Guest virtio/vDPA RX queue consumer index (for 0-core wakeups).
    pub rx_ring_cons_idx: AtomicU32,
    /// Bitmask of parked vCPU indices (0..63) that have stranded local runqueue tasks or RCU work.
    pub stranded_work_bitmap: AtomicU64,
    /// Guest counter (`rdtsc` or `CNTVCT_EL0` in the guest) since which runnable threads have been waiting for a
    /// vCPU, or 0 if none wait. `pylond` converts it with `guest_tsc_offset`.
    pub head_wait_tsc: AtomicU64,
    /// Next guest timer deadline in the guest counter, or 0 (used by pylond to wake a 0-core idle VM).
    /// `pylond` converts it with `guest_tsc_offset`.
    pub next_timer_tsc: AtomicU64,
    /// Monotonically increasing guest heartbeat counter.
    pub guest_heartbeat: AtomicU64,
    pub _pad: GuestBytes<16>,
}

impl PylonTelemetry {
    /// Creates a zero-initialized `PylonTelemetry` instance.
    #[inline]
    pub const fn new() -> Self {
        Self {
            runnable_threads: AtomicU32::new(0),
            rx_ring_cons_idx: AtomicU32::new(0),
            stranded_work_bitmap: AtomicU64::new(0),
            head_wait_tsc: AtomicU64::new(0),
            next_timer_tsc: AtomicU64::new(0),
            guest_heartbeat: AtomicU64::new(0),
            _pad: guest_bytes(),
        }
    }

    /// Resets all telemetry fields to zero.
    #[inline]
    pub fn reset(&self) {
        self.runnable_threads.store(0, Ordering::Release);
        self.rx_ring_cons_idx.store(0, Ordering::Release);
        self.stranded_work_bitmap.store(0, Ordering::Release);
        self.head_wait_tsc.store(0, Ordering::Release);
        self.next_timer_tsc.store(0, Ordering::Release);
        self.guest_heartbeat.store(0, Ordering::Release);
    }
}

impl Default for PylonTelemetry {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// Cache Lines 2..65: One 64-byte slot per vCPU.
/// Lower 32 bytes are Guest-written; Upper 32 bytes are Host-written.
///
/// The guest can write all of it. `state`, `revoke_requested`, `assigned_pcpu`,
/// `park_on_boot`, `host_tid`, `yield_count`, `revoke_deadline_tsc` and
/// `park_timer_deadline_tsc` are copies, for the guest, of the fields of the same name in [`PylonHostVcpuSlot`], which the VMM and `pylond`
/// act on; the one exception is `state`, where the guest asks to park by writing `PARKING`.
#[repr(C, align(64))]
#[derive(Debug)]
pub struct PylonVcpuSlot {
    // --- Lower 32B: Written by Guest / VMM vCPU thread ---
    /// Current vCPU state (`VCPU_STATE_*`). The guest writes only `PARKING`, for its own
    /// vCPU, over `RUNNING` (or over `PARKED` while parked inside KVM); the VMM writes every
    /// other transition. `pylond` never writes it.
    pub state: AtomicU8,
    /// Non-zero when the guest vCPU holds a spinlock, is in an IRQ handler, or has preemption disabled.
    pub in_critical_section: AtomicU8,
    pub _pad_guest: GuestBytes<6>,
    /// Host counter when the VMM last parked this vCPU. Written by the VMM.
    pub last_yield_tsc: AtomicU64,
    /// Number of times the VMM parked this vCPU, cooperatively or forced. Written by the VMM,
    /// before it publishes `VCPU_STATE_PARKED`.
    pub yield_count: AtomicU64,
    /// Host counter value at which the guest's timer on this vCPU (the TSC deadline on x86_64,
    /// the virtual timer's compare value on aarch64) was due when the VMM parked it, or 0 if no timer was armed or the VMM couldn't read it. Written by the VMM
    /// before it publishes `VCPU_STATE_PARKED`, and cleared when the vCPU runs again. For a
    /// vCPU parked inside KVM, KVM fires the timer itself, and `pylond` only uses this to pick
    /// which vCPU of a VM gets a core first.
    pub park_timer_deadline_tsc: AtomicU64,

    // --- Upper 32B: Written by Host (pylond & VMM init) ---
    /// Set to 1 by `pylond` when requesting this vCPU to yield its physical core; cleared by
    /// the VMM when it parks the vCPU.
    pub revoke_requested: AtomicU8,
    /// Physical CPU core ID (pCPU) assigned to this vCPU, or reserved for it during a
    /// revocation, by `pylond`; `PCPU_UNASSIGNED` if none. The VMM initializes it.
    pub assigned_pcpu: AtomicU8,
    /// Non-zero while the VMM wants this vCPU parked once the guest has booted. The VMM sets it
    /// when the vCPU's thread starts, for vCPUs beyond `initial_active_vcpus`, and leaves the
    /// vCPU running so the guest can bring it online. When the guest reports it is up (a
    /// non-zero `guest_heartbeat`), `pylond` sets `revoke_requested` and signals the thread; the
    /// VMM then parks the vCPU at once and clears this byte. 0 before ABI v2 used these bytes.
    pub park_on_boot: AtomicU8,
    pub _pad_host: GuestBytes<1>,
    /// Host Linux Thread ID (pid_t from gettid()) for this vCPU thread. Written by VMM at boot.
    /// A copy for the guest: `pylond` uses `PylonHostVcpuSlot::host_tid`.
    pub host_tid: AtomicU32,
    /// Host counter deadline after which the VMM force-parks the vCPU if it hasn't agreed to park.
    /// Written by `pylond` before it sets `revoke_requested`.
    pub revoke_deadline_tsc: AtomicU64,
    /// Number of times the VMM force-parked this vCPU. Written by the VMM.
    pub forced_preempt_count: AtomicU64,
    /// Guest counter minus host counter (wrapping) on this vCPU, or 0 if the VMM didn't measure it.
    /// Written by the VMM before the vCPU first runs. See [`PylonSharedPage::guest_to_host_tsc`].
    pub guest_tsc_offset: AtomicU64,
}

impl PylonVcpuSlot {
    /// Creates a new parked `PylonVcpuSlot`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(VCPU_STATE_PARKED),
            in_critical_section: AtomicU8::new(0),
            _pad_guest: guest_bytes(),
            last_yield_tsc: AtomicU64::new(0),
            yield_count: AtomicU64::new(0),
            park_timer_deadline_tsc: AtomicU64::new(0),
            revoke_requested: AtomicU8::new(0),
            assigned_pcpu: AtomicU8::new(PCPU_UNASSIGNED),
            park_on_boot: AtomicU8::new(0),
            _pad_host: guest_bytes(),
            host_tid: AtomicU32::new(0),
            revoke_deadline_tsc: AtomicU64::new(0),
            forced_preempt_count: AtomicU64::new(0),
            guest_tsc_offset: AtomicU64::new(0),
        }
    }

    /// Resets the vCPU slot to default parked state.
    #[inline]
    pub fn reset(&self) {
        self.state.store(VCPU_STATE_PARKED, Ordering::Release);
        self.in_critical_section.store(0, Ordering::Release);
        self.last_yield_tsc.store(0, Ordering::Release);
        self.yield_count.store(0, Ordering::Release);
        self.park_timer_deadline_tsc.store(0, Ordering::Release);
        self.revoke_requested.store(0, Ordering::Release);
        self.assigned_pcpu.store(PCPU_UNASSIGNED, Ordering::Release);
        self.park_on_boot.store(0, Ordering::Release);
        self.host_tid.store(0, Ordering::Release);
        self.revoke_deadline_tsc.store(0, Ordering::Release);
        self.forced_preempt_count.store(0, Ordering::Release);
        self.guest_tsc_offset.store(0, Ordering::Release);
    }
}

impl Default for PylonVcpuSlot {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// Full 2-page (8192-byte) shared memory region mapped at /dev/shm/<vm-id>-pylon.
#[repr(C, align(4096))]
#[derive(Debug)]
pub struct PylonSharedPage {
    pub header: PylonHeader,
    pub telemetry: PylonTelemetry,
    pub vcpus: [PylonVcpuSlot; MAX_VCPUS],
    pub _tail_pad: GuestBytes<3968>, // Pad to exact 8192 bytes (2 * 4096B pages)
}

impl PylonSharedPage {
    /// Initializes a `PylonSharedPage` in place with the given VM metadata.
    #[inline]
    pub fn init(&mut self, vm_id: u64, num_vcpus: u32, tsc_khz: u64) {
        self.header = PylonHeader::new(vm_id, num_vcpus, tsc_khz);
        self.telemetry.reset();
        for slot in &self.vcpus {
            slot.reset();
        }
        clear_guest_bytes(&self._tail_pad);
    }

    /// Counts how many vCPUs are currently in `VCPU_STATE_RUNNING` or `VCPU_STATE_WAKING`.
    #[inline]
    pub fn active_vcpu_count(&self) -> u32 {
        let limit = (self.header.num_vcpus.load(Ordering::Acquire) as usize).min(MAX_VCPUS);
        let mut count = 0u32;
        let mut idx = 0;
        while idx < limit {
            let st = self.vcpus[idx].state.load(Ordering::Acquire);
            if st == VCPU_STATE_RUNNING || st == VCPU_STATE_WAKING {
                count += 1;
            }
            idx += 1;
        }
        count
    }

    /// Converts a guest counter value written by the guest (`head_wait_tsc`, `next_timer_tsc`)
    /// to the host counter, using vCPU 0's `guest_tsc_offset`. KVM keeps a VM's vCPU counters
    /// in sync, so one offset serves the whole VM. Returns 0 for 0 ("not set"), and `guest_tsc`
    /// unchanged if the offset is unknown. Assumes the guest counter runs at the host rate (no
    /// TSC scaling on x86_64, and no differing counter frequency on aarch64).
    #[inline]
    pub fn guest_to_host_tsc(&self, guest_tsc: u64) -> u64 {
        if guest_tsc == 0 {
            return 0;
        }
        guest_tsc.wrapping_sub(self.vcpus[0].guest_tsc_offset.load(Ordering::Acquire))
    }
}

/// Magic value in `PylonHostHeader::magic` ("PYLONHP1").
pub const PYLON_HOST_MAGIC: u64 = 0x5059_4C4F_4E48_5031;
/// Version of the host page in `PylonHostHeader::version`. It changes on its own, without
/// [`PYLON_ABI_VERSION`]: the guest never sees the host page.
pub const PYLON_HOST_VERSION: u32 = 3;
/// Offset of the [`PylonHostPage`] in the shared memory file, right after the shared page.
pub const PYLON_HOST_PAGE_OFFSET: usize = PYLON_SHARED_PAGE_SIZE;
/// Size in bytes of the [`PylonHostPage`].
pub const PYLON_HOST_PAGE_SIZE: usize = 8192;
/// Size in bytes of the shared memory file: the shared page, then the host page.
pub const PYLON_SHM_FILE_SIZE: usize = PYLON_HOST_PAGE_OFFSET + PYLON_HOST_PAGE_SIZE;

/// Header of the [`PylonHostPage`], written by the VMM at VM creation.
#[repr(C, align(64))]
#[derive(Debug)]
pub struct PylonHostHeader {
    pub magic: u64,
    pub version: u32,
    /// Non-zero while `pylond`'s engine may be asleep (`spec/11-adaptive-engine.md` §3.5).
    /// Written by `pylond`. A VMM that gave `pylond` an engine doorbell writes it after it
    /// publishes a vCPU state, if this is set, so the engine notices at once. Taken from bytes
    /// that were reserved (zero), so the host page version doesn't change: a VMM that doesn't
    /// read it never rings, and a `pylond` that doesn't write it is never asleep.
    pub engine_waiting: AtomicU32,
    pub _reserved: [u8; 48],
}

impl PylonHostHeader {
    /// Creates a new initialized `PylonHostHeader`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            magic: PYLON_HOST_MAGIC,
            version: PYLON_HOST_VERSION,
            engine_waiting: AtomicU32::new(0),
            _reserved: [0u8; 48],
        }
    }

    /// Returns `true` if the magic value and version are valid.
    #[inline]
    pub const fn is_valid(&self) -> bool {
        self.magic == PYLON_HOST_MAGIC && self.version == PYLON_HOST_VERSION
    }
}

impl Default for PylonHostHeader {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// The host's copy of a vCPU's park state and thread, which only the VMM and `pylond` can write.
///
/// The guest can write the whole shared page, whatever the field docs of [`PylonVcpuSlot`]
/// say, so neither the VMM nor `pylond` acts on what it reads there, except the guest's own
/// `PARKING` request. The fields of the same name in [`PylonVcpuSlot`] are copies for the
/// guest: the guest learns of a revocation from `revoke_requested` there.
#[repr(C, align(64))]
#[derive(Debug)]
pub struct PylonHostVcpuSlot {
    /// `VCPU_STATE_PARKED` or `VCPU_STATE_RUNNING`. Written by the VMM.
    pub state: AtomicU8,
    /// Set to 1 by `pylond` when requesting this vCPU to yield its physical core; cleared by
    /// the VMM when it parks the vCPU.
    pub revoke_requested: AtomicU8,
    /// Physical CPU core ID (pCPU) assigned to this vCPU, or reserved for it during a
    /// revocation, by `pylond`; `PCPU_UNASSIGNED` if none. The VMM initializes it.
    pub assigned_pcpu: AtomicU8,
    /// Non-zero while the VMM wants this vCPU parked once the guest has booted. Written by the
    /// VMM (see `PylonVcpuSlot::park_on_boot`).
    pub park_on_boot: AtomicU8,
    /// The vCPU thread's Linux thread ID, or 0 until its thread starts. Written by the VMM.
    /// `pylond` signals this thread and gives it the pCPUs it assigns to the vCPU.
    pub host_tid: AtomicU32,
    /// Number of times the VMM parked this vCPU, cooperatively or forced. Written by the VMM,
    /// before it publishes `VCPU_STATE_PARKED`.
    pub yield_count: AtomicU64,
    /// Host counter deadline after which the VMM force-parks the vCPU if it hasn't agreed to park.
    /// Written by `pylond` before it sets `revoke_requested`.
    pub revoke_deadline_tsc: AtomicU64,
    /// Host counter value at which the guest's timer on this vCPU was due when the VMM parked
    /// it, or 0 (see `PylonVcpuSlot::park_timer_deadline_tsc`). Written by the VMM.
    pub park_timer_deadline_tsc: AtomicU64,
    /// Incremented by the VMM just before the vCPU thread enters `KVM_RUN` and again when it
    /// returns, so it is odd while the thread is in the guest. `pylond` holds back a repeated
    /// kick signal while the thread is out of the guest since the last one: the signal would
    /// only interrupt the VMM. Stays 0 with a VMM that doesn't count.
    pub kvm_run_seq: AtomicU32,
    pub _reserved: [u8; 28],
}

impl PylonHostVcpuSlot {
    /// Creates a new parked `PylonHostVcpuSlot`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(VCPU_STATE_PARKED),
            revoke_requested: AtomicU8::new(0),
            assigned_pcpu: AtomicU8::new(PCPU_UNASSIGNED),
            park_on_boot: AtomicU8::new(0),
            host_tid: AtomicU32::new(0),
            yield_count: AtomicU64::new(0),
            revoke_deadline_tsc: AtomicU64::new(0),
            park_timer_deadline_tsc: AtomicU64::new(0),
            kvm_run_seq: AtomicU32::new(0),
            _reserved: [0u8; 28],
        }
    }

    /// Resets the vCPU slot to default parked state.
    #[inline]
    pub fn reset(&self) {
        self.state.store(VCPU_STATE_PARKED, Ordering::Release);
        self.revoke_requested.store(0, Ordering::Release);
        self.assigned_pcpu.store(PCPU_UNASSIGNED, Ordering::Release);
        self.park_on_boot.store(0, Ordering::Release);
        self.host_tid.store(0, Ordering::Release);
        self.yield_count.store(0, Ordering::Release);
        self.revoke_deadline_tsc.store(0, Ordering::Release);
        self.park_timer_deadline_tsc.store(0, Ordering::Release);
        self.kvm_run_seq.store(0, Ordering::Release);
    }
}

impl Default for PylonHostVcpuSlot {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

/// The part of the shared memory file the guest doesn't see, at [`PYLON_HOST_PAGE_OFFSET`].
/// The VMM maps only the [`PylonSharedPage`] into the guest; it and `pylond` map both.
#[repr(C, align(4096))]
#[derive(Debug)]
pub struct PylonHostPage {
    pub header: PylonHostHeader,
    pub vcpus: [PylonHostVcpuSlot; MAX_VCPUS],
    pub _tail_pad: [u8; 4032], // Pad to exact 8192 bytes (2 * 4096B pages)
}

impl PylonHostPage {
    /// Initializes a `PylonHostPage` in place.
    #[inline]
    pub fn init(&mut self) {
        self.header = PylonHostHeader::new();
        for slot in &self.vcpus {
            slot.reset();
        }
        self._tail_pad.fill(0);
    }
}

// Compile-time layout assertions required by Specification 01.
const _: () = {
    assert!(size_of::<PylonHeader>() == 64);
    assert!(align_of::<PylonHeader>() == 64);
    assert!(size_of::<PylonTelemetry>() == 64);
    assert!(align_of::<PylonTelemetry>() == 64);
    assert!(size_of::<PylonVcpuSlot>() == 64);
    assert!(align_of::<PylonVcpuSlot>() == 64);
    assert!(size_of::<PylonSharedPage>() == 8192);
    assert!(align_of::<PylonSharedPage>() == 4096);
    assert!(offset_of!(PylonVcpuSlot, revoke_requested) == 32);
    assert!(offset_of!(PylonVcpuSlot, park_on_boot) == 34);
    assert!(offset_of!(PylonVcpuSlot, host_tid) == 36);
    assert!(offset_of!(PylonVcpuSlot, park_timer_deadline_tsc) == 24);
    assert!(offset_of!(PylonVcpuSlot, guest_tsc_offset) == 56);
    assert!(offset_of!(PylonSharedPage, header) == 0);
    assert!(offset_of!(PylonSharedPage, telemetry) == 64);
    assert!(offset_of!(PylonSharedPage, vcpus) == 128);
    assert!(size_of::<PylonHostHeader>() == 64);
    assert!(offset_of!(PylonHostHeader, engine_waiting) == 12);
    assert!(size_of::<PylonHostVcpuSlot>() == 64);
    assert!(align_of::<PylonHostVcpuSlot>() == 64);
    assert!(offset_of!(PylonHostVcpuSlot, host_tid) == 4);
    assert!(offset_of!(PylonHostVcpuSlot, park_timer_deadline_tsc) == 24);
    assert!(offset_of!(PylonHostVcpuSlot, kvm_run_seq) == 32);
    assert!(size_of::<PylonHostPage>() == PYLON_HOST_PAGE_SIZE);
    assert!(align_of::<PylonHostPage>() == 4096);
    assert!(offset_of!(PylonHostPage, vcpus) == 64);
    assert!(PYLON_HOST_PAGE_OFFSET.is_multiple_of(align_of::<PylonHostPage>()));
};

#[cfg(test)]
mod tests {
    use core::mem::zeroed;

    use super::*;

    #[test]
    fn test_abi_struct_sizes_and_offsets() {
        assert_eq!(size_of::<PylonHeader>(), 64);
        assert_eq!(align_of::<PylonHeader>(), 64);
        assert_eq!(size_of::<PylonTelemetry>(), 64);
        assert_eq!(align_of::<PylonTelemetry>(), 64);
        assert_eq!(size_of::<PylonVcpuSlot>(), 64);
        assert_eq!(align_of::<PylonVcpuSlot>(), 64);
        assert_eq!(size_of::<PylonSharedPage>(), PYLON_SHARED_PAGE_SIZE);
        assert_eq!(size_of::<PylonSharedPage>(), 8192);
        assert_eq!(align_of::<PylonSharedPage>(), 4096);
        assert_eq!(offset_of!(PylonVcpuSlot, revoke_requested), 32);
        assert_eq!(offset_of!(PylonVcpuSlot, park_on_boot), 34);
        assert_eq!(offset_of!(PylonVcpuSlot, host_tid), 36);
        assert_eq!(offset_of!(PylonSharedPage, header), 0);
        assert_eq!(offset_of!(PylonSharedPage, telemetry), 64);
        assert_eq!(offset_of!(PylonSharedPage, vcpus), 128);
    }

    #[test]
    fn test_shared_page_initialization() {
        // SAFETY: All fields in PylonSharedPage are valid when zero-initialized.
        let mut page: PylonSharedPage = unsafe { zeroed() };
        page.init(42, 8, 3_000_000);
        assert!(page.header.is_valid());
        assert_eq!(page.header.magic.load(Ordering::Relaxed), PYLON_MAGIC);
        assert_eq!(
            page.header.version.load(Ordering::Relaxed),
            PYLON_ABI_VERSION
        );
        assert_eq!(page.header.vm_id.load(Ordering::Relaxed), 42);
        assert_eq!(page.header.num_vcpus.load(Ordering::Relaxed), 8);
        assert_eq!(page.header.tsc_khz.load(Ordering::Relaxed), 3_000_000);
        assert_eq!(page.active_vcpu_count(), 0);
        assert_eq!(
            page.vcpus[0].assigned_pcpu.load(Ordering::Acquire),
            PCPU_UNASSIGNED
        );
    }

    #[test]
    fn test_host_page_initialization() {
        // SAFETY: All fields in PylonHostPage are valid when zero-initialized.
        let mut page: PylonHostPage = unsafe { zeroed() };
        assert!(!page.header.is_valid());
        page.init();
        assert!(page.header.is_valid());
        assert_eq!(
            page.vcpus[0].state.load(Ordering::Acquire),
            VCPU_STATE_PARKED
        );
        assert_eq!(
            page.vcpus[0].assigned_pcpu.load(Ordering::Acquire),
            PCPU_UNASSIGNED
        );
        assert_eq!(page.vcpus[0].host_tid.load(Ordering::Acquire), 0);
    }

    #[test]
    fn test_guest_to_host_tsc() {
        // SAFETY: All fields in PylonSharedPage are valid when zero-initialized.
        let mut page: PylonSharedPage = unsafe { zeroed() };
        page.init(1, 2, 0);
        // Unknown offset: guest TSC is taken as host TSC.
        assert_eq!(page.guest_to_host_tsc(5_000), 5_000);
        assert_eq!(page.guest_to_host_tsc(0), 0);

        // KVM starts a guest's TSC near 0, so the offset is usually "negative".
        let host_at_start: u64 = 1_000_000_000;
        page.vcpus[0]
            .guest_tsc_offset
            .store(0u64.wrapping_sub(host_at_start), Ordering::Release);
        assert_eq!(page.guest_to_host_tsc(5_000), host_at_start + 5_000);
        assert_eq!(page.guest_to_host_tsc(0), 0);
    }
}
