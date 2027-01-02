// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use core::arch::asm;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{__cpuid_count, _mm_pause};
#[cfg(not(target_arch = "x86_64"))]
use core::hint::spin_loop;
use std::array::from_fn;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::thread;
use std::time::{Duration, Instant};

use log::{info, warn};
use pylon_abi::clock::{architectural_counter_khz, read_counter};
use pylon_abi::{
    MAX_VCPUS, PCPU_UNASSIGNED, PylonHostVcpuSlot, VCPU_STATE_PARKED, VCPU_STATE_RUNNING,
};
use scx_pylon::{EngineEvents, EngineEventsDrained, PcpuOwnerFlags};

use crate::wait::{self, Drained, EngineSleeper, ResumeLatencyLimit, monotonic_ns};
use crate::{
    CoreState, EngineCounters, Error, MAX_PCPUS, MAX_VM_SLOTS, PcpuOwnerTable, VM_SLOT_NONE,
    VmHandle, VmSnapshot, VmVcpusTable, WakeReason, WriteWatch, pin_current_thread_to_core,
};

/// Maximum number of concurrent VMs evaluated per stack-allocated sweep in Plane 2.
pub const MAX_TRACKED_VMS: usize = 64;

/// x86_64 TSC rate (3.0 GHz = 3,000,000 kHz) assumed when neither a VM's header nor a host
/// measurement gives one. Use [`default_counter_khz`], which prefers the architectural rate.
pub const DEFAULT_TSC_KHZ: u64 = 3_000_000;

/// Counter rate in kHz assumed when neither a VM's header nor a host measurement gives one: the
/// architectural rate where there is one (`CNTFRQ_EL0` on aarch64), else [`DEFAULT_TSC_KHZ`].
pub fn default_counter_khz() -> u64 {
    architectural_counter_khz().unwrap_or(DEFAULT_TSC_KHZ)
}

/// Default revocation grace period in microseconds (`spec/00-architecture.md` & `spec/02-pylond-arbiter.md`).
pub const REVOKE_GRACE_PERIOD_US: u64 = 8;

/// How long after a revocation's deadline `pylond` keeps waiting for the donor to park before it
/// hands the core over anyway (`spec/06-guest-kick-path.md` §4.5).
pub const FORCE_HANDOFF_US: u64 = 50;

/// Interval at which `pylond` first re-sends the kick signal to a donor that hasn't parked. A
/// signal that lands while the vCPU thread is outside `KVM_RUN` doesn't stop its next guest
/// entry. The interval doubles with each signal, up to `REVOKE_RESIGNAL_MAX_US`.
pub const REVOKE_RESIGNAL_US: u64 = 10;

/// Longest interval between kick signals to a donor that hasn't parked. A donor the VMM can't
/// park yet, because the guest has interrupts off (`spec/08-park-in-kvm.md` §3.4), needs time
/// in the guest to turn them back on, and each signal takes that from it: on a nested host, a
/// guest entry costs about as long as `REVOKE_RESIGNAL_US`.
pub const REVOKE_RESIGNAL_MAX_US: u64 = 1000;

/// Interval at which `pylond` first re-signals an assigned vCPU of a VM that parks inside KVM
/// and hasn't woken yet. The re-signal only covers a signal that landed just before the vCPU
/// thread re-entered `KVM_RUN`; the VMM takes tens of microseconds to wake a vCPU, and a signal
/// meanwhile only interrupts it (spec 06 S6, #53). The interval doubles with each signal, up to
/// `REVOKE_RESIGNAL_MAX_US`.
pub const WAKE_RESIGNAL_US: u64 = 100;

/// How long a parked vCPU that KVM woke may stay runnable, sharing its VM's cores, before it
/// counts as demand for a core of its own (`spec/08-park-in-kvm.md` §4.2).
pub const WOKEN_DEMAND_US: u64 = 4_000;

/// Longest time a core given to a woken vCPU stays wanted while the guest agent hasn't reported
/// since (`spec/08-park-in-kvm.md` §4.2). The agent reports every 50 ms by default; a guest
/// without one gets the same bound.
pub const WOKEN_GRANT_HOLD_US: u64 = 50_000;

/// How long a core stays wanted that a zero-core wakeup got for a VM that parks in the VMM. The
/// guest has yet to handle the timer: taken back before, the vCPU parks with the timer still
/// due, and the VM takes a core again at once, or with the timer fired but not armed again, and
/// nothing asks for a core for the work it woke (#197). A report of the guest agent doesn't end
/// this: the agent's own vCPU would park before the agent arms its next timer.
pub const TIMER_GRANT_HOLD_US: u64 = 4_000;

/// How long a VM must have held a core before a VM that only wants a spare core for a woken
/// vCPU may take it (`spare_only`). Two idle VMs whose vCPUs wake for interrupts would otherwise
/// trade a spare core each time one of them woke, as soon as the other's guest agent reported no
/// demand again, each move a forced preemption: about 70 a second with agents reporting every
/// millisecond.
pub const SPARE_CORE_TENURE_US: u64 = 1_000_000;

/// How often a VM woken from zero cores may take a core from a donor at its `min_cores`. The
/// wakeup's urgency comes from timers and telemetry the guest writes, so without a limit a
/// guest that parks and wakes again and again would keep taking cores below other VMs' floor.
pub const FLOOR_PREEMPT_INTERVAL_US: u64 = 10_000;

/// How long a VM keeps a core it took from a VM that wanted it as much. Two VMs that both want
/// more than their share would otherwise keep an uneven split for good: with three cores and
/// equal weights, one has two and the other one, and neither rule that moves a core applies.
/// After this long, the core above the even split moves to the other VM, so the split rotates.
/// Each move is a forced preemption, so at 10 ms the handoffs cost about 1% of the core.
pub const SHARE_ROTATION_US: u64 = 10_000;

/// How long a vCPU keeps its VM's core while another vCPU of the VM is parked, in a VM that parks
/// in the VMM. `runnable_threads` counts the tasks queued on parked vCPUs too, so a VM can hold
/// the cores it wants on vCPUs that are idle, or that spin on a lock a parked one holds. Nothing
/// else would move them (#197). The two vCPUs trade caches and a forced preemption each time: at
/// 10 ms, a VM with more busy vCPUs than cores lost over a quarter of its throughput.
pub const VCPU_ROTATION_US: u64 = 100_000;

/// Delay between polling sweeps in nanoseconds (~1000 cycles on a 3 GHz core). The engine turns it
/// into counter ticks with the host rate, so it doesn't depend on the counter's frequency.
pub const SWEEP_INTERVAL_NS: u64 = 333;

/// Default for `--engine-fallback-us`: the longest the adaptive engine sleeps after a sweep
/// (spec 11 §3.4).
pub const DEFAULT_FALLBACK_US: u64 = 500;

/// Default for `--engine-spin-us`: the adaptive engine doesn't sleep for less (spec 11 §3.2).
pub const DEFAULT_SPIN_US: u64 = 20;

/// Default for `--engine-linger-us`: how long the adaptive engine keeps sweeping after a handoff
/// or an event (spec 11 §3.2, Q2). 0 sleeps as soon as nothing is in flight.
pub const DEFAULT_LINGER_US: u64 = 0;

/// Default for `--engine-resume-latency-us`: the adaptive engine's CPU's idle exit latency
/// limit (spec 11 §3.9).
pub const DEFAULT_RESUME_LATENCY_US: u64 = 10;

/// How the engine waits between sweeps (`spec/11-adaptive-engine.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineMode {
    /// Sweep every `SWEEP_INTERVAL_NS`, always.
    Poll,
    /// Sweep while a handoff is in flight; otherwise sleep until the next deadline, or for at
    /// most `fallback_us` after the last sweep. Never sleep for less than `spin_us`, nor within
    /// `linger_us` of a handoff in flight or a doorbell or `scx_pylon` wake-up. Limit the CPU's
    /// resume latency to `resume_latency_us` while running, unless it is 0.
    Adaptive {
        fallback_us: u64,
        spin_us: u64,
        linger_us: u64,
        resume_latency_us: u64,
    },
}

/// What the adaptive engine needs while it runs (`MatrixEngine::start_adaptive`).
struct Adaptive {
    /// Whether the VMs were told the engine may sleep.
    waiting: bool,
    /// The snapshot whose doorbells are in the sleeper's set.
    synced: Option<Arc<Vec<VmHandle>>>,
    /// The doorbells in the sleeper's set.
    registered: Vec<RawFd>,
    sleeper: EngineSleeper,
    fallback_cycles: u64,
    spin_cycles: u64,
    linger_cycles: u64,
    /// The engine keeps sweeping until then: `linger_cycles` after the last sweep that found a
    /// handoff in flight, or after the last wake-up by a doorbell or `scx_pylon`.
    linger_until_tsc: u64,
    /// Restores the CPU's resume latency limit when the engine stops.
    _resume_limit: Option<ResumeLatencyLimit>,
}

/// The engine's busy time and sweeps since it last published them to `EngineCounters`.
struct SweepStats {
    busy_cycles: u64,
    sweeps: u64,
    published_tsc: u64,
    counter_khz: u64,
}

impl SweepStats {
    fn new(now_tsc: u64, counter_khz: u64) -> Self {
        Self {
            busy_cycles: 0,
            sweeps: 0,
            published_tsc: now_tsc,
            counter_khz,
        }
    }

    /// Counts a sweep from `start_tsc` to `end_tsc`, and publishes the counts once a
    /// millisecond, so the exporter's reads don't pull the line away every sweep.
    fn record(&mut self, start_tsc: u64, end_tsc: u64, counters: &EngineCounters) {
        self.busy_cycles += end_tsc.saturating_sub(start_tsc);
        self.sweeps += 1;
        if end_tsc.saturating_sub(self.published_tsc) >= self.counter_khz {
            self.publish(counters);
            self.published_tsc = end_tsc;
        }
    }

    fn publish(&mut self, counters: &EngineCounters) {
        counters.add(self.busy_cycles, self.sweeps, self.counter_khz);
        (self.busy_cycles, self.sweeps) = (0, 0);
    }
}

/// Converts `cycles` counter ticks at `counter_khz` to nanoseconds.
fn cycles_to_ns(cycles: u64, counter_khz: u64) -> u64 {
    u64::try_from(u128::from(cycles) * 1_000_000 / u128::from(counter_khz.max(1)))
        .unwrap_or(u64::MAX)
}

/// What the adaptive engine does after a sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// Sweep again after `SWEEP_INTERVAL_NS`.
    Sweep,
    /// Sleep until `until_tsc`.
    Sleep { until_tsc: u64, reason: WakeReason },
}

impl Wait {
    /// Sweeps instead of sleeping before `linger_until_tsc`: one handoff or wake-up is often
    /// followed by another within microseconds, such as a reply to the vCPU just woken.
    pub(crate) fn linger(self, now_tsc: u64, linger_until_tsc: u64) -> Self {
        match self {
            Self::Sleep { .. } if now_tsc < linger_until_tsc => Self::Sweep,
            wait => wait,
        }
    }
}

/// Default CPU the polling engine pins itself to.
pub const DEFAULT_ENGINE_CPU: usize = 1;

/// `AT_HWCAP2` bit for `WFET`/`WFIT` (`FEAT_WFxT`), from the kernel's `asm/hwcap.h`.
#[cfg(target_arch = "aarch64")]
const HWCAP2_WFXT: libc::c_ulong = 1 << 31;

/// Longest SMT sibling ring followed when placing vCPUs.
const MAX_SMT: usize = 8;

/// Finds the host counter rate in kHz: the architectural rate where there is one (`CNTFRQ_EL0` on
/// aarch64), else measured against `CLOCK_MONOTONIC` over `window` (the TSC on x86_64). Returns
/// `None` where there is no counter.
pub fn calibrate_tsc_khz(window: Duration) -> Option<u64> {
    if let Some(khz) = architectural_counter_khz() {
        return Some(khz);
    }
    let start = Instant::now();
    let start_tsc = read_tsc();
    if start_tsc == 0 {
        return None;
    }
    thread::sleep(window);
    let cycles = read_tsc().saturating_sub(start_tsc);
    let nanos = u64::try_from(start.elapsed().as_nanos()).ok()?;
    if nanos == 0 || cycles == 0 {
        return None;
    }
    // cycles per nanosecond * 1e6 = kHz
    u64::try_from(u128::from(cycles) * 1_000_000 / u128::from(nanos)).ok()
}

/// Converts nanoseconds to counter ticks at `counter_khz`, at least 1.
fn ns_to_cycles(nanos: u64, counter_khz: u64) -> u64 {
    u64::try_from(u128::from(nanos) * u128::from(counter_khz) / 1_000_000)
        .unwrap_or(u64::MAX)
        .max(1)
}

/// Detects whether this CPU can wait until a counter value: `WAITPKG` (`tpause`, CPUID.07H:0H.ECX
/// bit 5) on x86_64, `FEAT_WFxT` (`WFET`, `HWCAP2_WFXT`) on aarch64.
#[inline]
pub fn detect_timed_wait() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: `cpuid` leaf 0 and leaf 7 are always safe to query on x86_64 processors.
        #[allow(unused_unsafe)]
        let (leaf0, leaf7) = unsafe { (__cpuid_count(0, 0), __cpuid_count(7, 0)) };
        if leaf0.eax < 7 {
            return false;
        }
        (leaf7.ecx & (1 << 5)) != 0
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: `getauxval` only reads the process's auxiliary vector.
        (unsafe { libc::getauxval(libc::AT_HWCAP2) } & HWCAP2_WFXT) != 0
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        false
    }
}

/// Reads the host counter: the TSC on x86_64, `CNTVCT_EL0` on aarch64 (`pylon_abi::clock`).
#[inline]
pub fn read_tsc() -> u64 {
    read_counter()
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn tpause_waitpkg(control: u32, deadline_tsc: u64) {
    let lo = deadline_tsc as u32;
    let hi = (deadline_tsc >> 32) as u32;
    // SAFETY: Caller verified CPUID `WAITPKG` support; `tpause ecx` (`66 0f ae f1`) pauses
    // execution in C0.1/C0.2 until `EDX:EAX` reaches `deadline_tsc` without touching memory.
    unsafe {
        asm!(
            ".byte 0x66, 0x0f, 0xae, 0xf1",
            in("ecx") control,
            in("edx") hi,
            in("eax") lo,
            options(nomem, nostack)
        );
    }
}

/// Waits until `CNTVCT_EL0` reaches `deadline` (or an event wakes the core earlier).
///
/// # Safety
///
/// The CPU must support `FEAT_WFxT`.
#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn wfet(deadline: u64) {
    // SAFETY: The caller verified `FEAT_WFxT`. `wfet x9` (`0xd5031009`, which is `0xd5031000 | Rt`;
    // `.inst` because the assembler needs the `wfxt` feature for the mnemonic) is a hint that waits
    // in a low-power state and touches no memory, so it can return at any time. `x9` is named so
    // the encoding's register is known.
    unsafe {
        asm!(
            ".inst 0xd5031009",
            in("x9") deadline,
            options(nomem, nostack, preserves_flags)
        );
    }
}

/// Pauses the polling core for `cycles` counter ticks: until `now_tsc + cycles` with `tpause` or
/// `WFET` when `has_timed_wait`, else with a spin-loop hint. It may return early.
#[inline]
pub fn pause_cycles(now_tsc: u64, cycles: u64, has_timed_wait: bool) {
    #[cfg(target_arch = "x86_64")]
    {
        if has_timed_wait {
            let target = now_tsc.wrapping_add(cycles);
            // SAFETY: `has_timed_wait` is only true when CPUID verified `WAITPKG` support.
            unsafe {
                tpause_waitpkg(0, target);
            }
        } else {
            // SAFETY: `_mm_pause` (`pause`) is always safe to execute on x86_64 processors.
            #[allow(unused_unsafe)]
            unsafe {
                _mm_pause();
            }
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if has_timed_wait {
            // SAFETY: `has_timed_wait` is only true when `HWCAP2_WFXT` reported `FEAT_WFxT`.
            unsafe {
                wfet(now_tsc.wrapping_add(cycles));
            }
        } else {
            spin_loop();
        }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (now_tsc, cycles, has_timed_wait);
        spin_loop();
    }
}

/// Per-VM demand evaluation record computed in Phase 1 on the stack (zero heap allocations).
#[derive(Debug, Clone, Copy)]
struct VmDemandEval {
    vm_idx: usize,
    vm_id: u64,
    min_cores: u32,
    assigned_cores: u32,
    incoming_cores: u32,
    desired_cores: u32,
    urgency: u64,
    zero_core_wakeup: bool,
    /// The cores it still needs are for woken vCPUs, and may only be spare ones: idle, or held
    /// above its floor by a VM that wants none.
    spare_only: bool,
}

/// The core `select_donor_pcpu` picked to revoke, and why.
#[derive(Debug, Clone, Copy)]
struct DonorPick {
    pcpu: usize,
    eval_idx: usize,
    vcpu: u8,
    /// The donor is at its `min_cores`.
    at_floor: bool,
    /// The donor wants the core and holds no more than its share, so the recipient keeps it
    /// for `SHARE_ROTATION_US`.
    share_move: bool,
}

/// What the engine read from one VM's `woken` mask in a sweep.
#[derive(Debug, Clone, Copy, Default)]
struct WokenEval {
    /// How many vCPUs still `PARKED` with no core assigned have been woken for
    /// `WOKEN_DEMAND_US` or longer.
    long: u32,
    /// The longest current wake, in counter ticks (0 if none).
    longest_cycles: u64,
    /// How many vCPUs still `PARKED` with no core assigned are woken now, for any time.
    now: u32,
}

/// The engine's record of one VM slot's woken vCPUs.
#[derive(Debug, Clone, Copy)]
struct WokenTrack {
    /// The VM that held the slot when the record was made (0 if none).
    vm_id: u64,
    /// The mask seen in the last sweep.
    mask: u64,
    /// When each vCPU of `mask` was first seen woken.
    since_tsc: [u64; MAX_VCPUS],
    /// Woken vCPU time not yet added to the VM's counters, in counter ticks: while the VM owned
    /// a core, and while it owned none.
    pending_cycles: [u64; 2],
}

impl WokenTrack {
    const EMPTY: Self = Self {
        vm_id: 0,
        mask: 0,
        since_tsc: [0; MAX_VCPUS],
        pending_cycles: [0; 2],
    };
}

impl VmDemandEval {
    const EMPTY: Self = Self {
        vm_idx: 0,
        vm_id: 0,
        min_cores: 0,
        assigned_cores: 0,
        incoming_cores: 0,
        desired_cores: 0,
        urgency: 0,
        zero_core_wakeup: false,
        spare_only: false,
    };

    #[inline]
    fn committed_cores(self) -> u32 {
        self.assigned_cores + self.incoming_cores
    }

    #[inline]
    fn needed_cores(self) -> u32 {
        self.desired_cores.saturating_sub(self.committed_cores())
    }
}

/// Plane 2: Real-Time Matrix Engine (pinned to one host CPU, `DEFAULT_ENGINE_CPU` unless set).
///
/// Executes the 3-phase microsecond arbitration loop with zero heap allocations, zero mutexes,
/// and zero blocking syscalls in steady state.
pub struct MatrixEngine {
    vm_snapshot: Arc<VmSnapshot>,
    pcpu_owners: Arc<PcpuOwnerTable>,
    core_states: [CoreState; MAX_PCPUS],
    /// The registration (`VmHandle::registration`) of the VM an `Assigned` core belongs to, or
    /// a `Revoking` core's donor.
    core_registration: [u64; MAX_PCPUS],
    /// The registration of a `Revoking` core's recipient.
    recipient_registration: [u64; MAX_PCPUS],
    managed_pcpus: [bool; MAX_PCPUS],
    eval_buf: [VmDemandEval; MAX_TRACKED_VMS],
    core_last_metered_tsc: [u64; MAX_PCPUS],
    /// The assigned vCPU's `yield_count` when its core was assigned: a higher count means the
    /// VMM has parked it since, so the core can be reclaimed.
    assigned_yield_count: [u64; MAX_PCPUS],
    /// Whether the assigned vCPU was `RUNNING` when its core was assigned, so it wasn't woken.
    /// Seen `PARKED` since, it parked even if `yield_count` didn't move from
    /// `assigned_yield_count`: the VMM may have bumped the count before the engine read it.
    assigned_running: [bool; MAX_PCPUS],
    /// TSC at which a `Revoking` core's revocation was requested (0 if none).
    revoke_requested_tsc: [u64; MAX_PCPUS],
    /// TSC at which the donor was last signalled after its deadline passed (0 if not yet).
    revoke_signalled_tsc: [u64; MAX_PCPUS],
    /// TSC at which the donor was first signalled (0 if not yet). `FORCE_HANDOFF_US` counts from
    /// here, so a donor always has that long to park after a signal, even if the engine ran late.
    revoke_first_signal_tsc: [u64; MAX_PCPUS],
    /// The donor's `kvm_run_seq` when it was last signalled (see `left_guest_since`).
    revoke_signalled_seq: [u32; MAX_PCPUS],
    /// The donor's `yield_count` when its revocation was requested. The donor has parked for the
    /// revocation only once it is `PARKED` with a higher count: a vCPU that was just assigned is
    /// still `PARKED` until its thread wakes.
    revoke_yield_count: [u64; MAX_PCPUS],
    /// TSC at which an assigned vCPU of a VM that parks inside KVM was last signalled to wake
    /// (0 if not, or once it left `PARKED`).
    wake_signalled_tsc: [u64; MAX_PCPUS],
    /// TSC at which that vCPU was first signalled to wake (0 if not yet).
    wake_first_signal_tsc: [u64; MAX_PCPUS],
    /// That vCPU's `kvm_run_seq` when it was last signalled to wake.
    wake_signalled_seq: [u32; MAX_PCPUS],
    /// TSC at which a core was assigned, until its vCPU is seen running (0 then, or if the
    /// core left `Assigned` first). For the wake and handoff latencies (spec 06 S6).
    wake_pending_tsc: [u64; MAX_PCPUS],
    /// TSC of the revocation request that handed the core over, while `wake_pending_tsc` is
    /// set (0 if the core was idle).
    handoff_requested_tsc: [u64; MAX_PCPUS],
    /// When the vCPU a core is assigned or being handed to was picked while woken, or for a
    /// zero-core wakeup of a VM that parks in the VMM (0 if neither), and the guest's
    /// `guest_heartbeat` then. The core stays wanted for a while (`count_woken_grants`). Read
    /// only while the core is `Assigned` or `Revoking`.
    woken_grant_tsc: [u64; MAX_PCPUS],
    woken_grant_heartbeat: [u64; MAX_PCPUS],
    /// When each core was last assigned to the VM that has it. Read only while it is `Assigned`.
    assigned_tsc: [u64; MAX_PCPUS],
    /// When each core was last assigned to the vCPU that has it: later than `assigned_tsc` once
    /// its VM rotated it (`VCPU_ROTATION_US`).
    vcpu_assigned_tsc: [u64; MAX_PCPUS],
    /// When each vCPU (by VM index in the snapshot) that kept running after a handoff without park
    /// was last signalled (0 if not yet).
    orphan_signalled_tsc: [[u64; MAX_VCPUS]; MAX_TRACKED_VMS],
    /// Each such vCPU's `kvm_run_seq` when it was last signalled.
    orphan_signalled_seq: [[u32; MAX_VCPUS]; MAX_TRACKED_VMS],
    /// Host TSC rate, used for every VM. The rate in a VM's header is never read: the guest can
    /// write the shared page, and every `*_tsc` field counts host ticks anyway.
    host_tsc_khz: u64,
    has_timed_wait: bool,
    engine_cpu: usize,
    /// How long a donor has to park before it is signalled (`REVOKE_GRACE_PERIOD_US` unless set).
    revoke_grace_us: u64,
    /// How long after the first signal the core is handed over anyway (`FORCE_HANDOFF_US`
    /// unless set).
    force_handoff_us: u64,
    /// SMT sibling ring: the next CPU on the same core, or the CPU itself.
    smt_next: [u16; MAX_PCPUS],
    /// Per-VM parked vCPU bitmasks shared with `scx_pylon` (`spec/08-park-in-kvm.md` §4.3).
    vm_vcpus: Arc<VmVcpusTable>,
    /// VM slots whose `parked` mask the engine last left non-zero.
    parked_slots: u64,
    /// Woken vCPUs by VM slot (`spec/08-park-in-kvm.md` §4.2).
    woken: Box<[WokenTrack; MAX_VM_SLOTS]>,
    /// When the previous sweep ran (0 before the first).
    last_poll_tsc: u64,
    /// Earliest time after the last sweep at which a sweep may act with no input changed
    /// (spec 11 §3.3); `u64::MAX` if none.
    next_deadline_tsc: u64,
    /// Counters the metrics exporter reads.
    counters: Arc<EngineCounters>,
    /// How the engine waits between sweeps.
    mode: EngineMode,
    /// What `scx_pylon` wakes the adaptive engine with, if it is attached.
    engine_events: Option<EngineEvents>,
    /// Bounds the engine's writes to VMs' `eventfd`s, if set.
    write_watch: Option<Arc<WriteWatch>>,
}

impl MatrixEngine {
    /// Creates a new `MatrixEngine` managing the specified tenant physical cores (`tenant_pcpus`).
    pub fn new(
        vm_snapshot: Arc<VmSnapshot>,
        pcpu_owners: Arc<PcpuOwnerTable>,
        tenant_pcpus: &[usize],
    ) -> Self {
        let mut managed_pcpus = [false; MAX_PCPUS];
        for &pcpu in tenant_pcpus {
            if pcpu < MAX_PCPUS {
                managed_pcpus[pcpu] = true;
            }
        }
        let has_timed_wait = detect_timed_wait();

        Self {
            vm_snapshot,
            pcpu_owners,
            core_states: [CoreState::Idle; MAX_PCPUS],
            core_registration: [0; MAX_PCPUS],
            recipient_registration: [0; MAX_PCPUS],
            managed_pcpus,
            eval_buf: [VmDemandEval::EMPTY; MAX_TRACKED_VMS],
            core_last_metered_tsc: [0; MAX_PCPUS],
            assigned_yield_count: [0; MAX_PCPUS],
            assigned_running: [false; MAX_PCPUS],
            revoke_requested_tsc: [0; MAX_PCPUS],
            revoke_signalled_tsc: [0; MAX_PCPUS],
            revoke_first_signal_tsc: [0; MAX_PCPUS],
            revoke_signalled_seq: [0; MAX_PCPUS],
            revoke_yield_count: [0; MAX_PCPUS],
            wake_signalled_tsc: [0; MAX_PCPUS],
            wake_first_signal_tsc: [0; MAX_PCPUS],
            wake_signalled_seq: [0; MAX_PCPUS],
            wake_pending_tsc: [0; MAX_PCPUS],
            handoff_requested_tsc: [0; MAX_PCPUS],
            woken_grant_tsc: [0; MAX_PCPUS],
            woken_grant_heartbeat: [0; MAX_PCPUS],
            assigned_tsc: [0; MAX_PCPUS],
            vcpu_assigned_tsc: [0; MAX_PCPUS],
            orphan_signalled_tsc: [[0; MAX_VCPUS]; MAX_TRACKED_VMS],
            orphan_signalled_seq: [[0; MAX_VCPUS]; MAX_TRACKED_VMS],
            vm_vcpus: Arc::new(VmVcpusTable::new_in_memory()),
            parked_slots: 0,
            woken: Box::new([WokenTrack::EMPTY; MAX_VM_SLOTS]),
            last_poll_tsc: 0,
            next_deadline_tsc: u64::MAX,
            counters: Arc::new(EngineCounters::default()),
            mode: EngineMode::Poll,
            engine_events: None,
            write_watch: None,
            host_tsc_khz: default_counter_khz(),
            has_timed_wait,
            engine_cpu: DEFAULT_ENGINE_CPU,
            revoke_grace_us: REVOKE_GRACE_PERIOD_US,
            force_handoff_us: FORCE_HANDOFF_US,
            smt_next: from_fn(|pcpu| pcpu as u16),
        }
    }

    /// Sets the host TSC rate used for every VM, such as a value from `calibrate_tsc_khz`.
    pub fn set_host_tsc_khz(&mut self, tsc_khz: u64) {
        if tsc_khz > 0 {
            self.host_tsc_khz = tsc_khz;
        }
    }

    /// Sets the SMT sibling ring (`scx_pylon::host_smt_ring`), so that VMs aren't given sibling
    /// threads of one core. Entries out of range are treated as CPUs without siblings.
    pub fn set_smt_ring(&mut self, ring: &[u32; MAX_PCPUS]) {
        for (pcpu, &next) in ring.iter().enumerate() {
            self.smt_next[pcpu] = if (next as usize) < MAX_PCPUS {
                next as u16
            } else {
                pcpu as u16
            };
        }
    }

    /// Returns the current `CoreState` of physical core `pcpu_id`.
    #[inline]
    pub fn core_state(&self, pcpu_id: usize) -> CoreState {
        self.core_states[pcpu_id]
    }

    /// Explicitly sets the `CoreState` of physical core `pcpu_id` (used for setup/testing).
    #[inline]
    /// Publishes parked vCPUs in `table`, the `scx_pylon` map, instead of heap memory.
    pub fn set_vm_vcpus(&mut self, table: Arc<VmVcpusTable>) {
        self.vm_vcpus = table;
    }

    /// Waits on `events` from `scx_pylon` in adaptive mode (spec 11 §3.6).
    pub fn set_engine_events(&mut self, events: EngineEvents) {
        self.engine_events = Some(events);
    }

    /// Sets how the engine waits between sweeps.
    pub fn set_mode(&mut self, mode: EngineMode) {
        self.mode = mode;
    }

    /// What the adaptive engine does after a sweep that started at `sweep_tsc` and ended at
    /// `end_tsc`: sweep again while a handoff is in flight or the next wake-up is less than
    /// `spin_cycles` away, otherwise sleep until the next deadline or, at the latest, until
    /// `fallback_cycles` after the sweep.
    pub(crate) fn plan_wait(
        &self,
        sweep_tsc: u64,
        end_tsc: u64,
        fallback_cycles: u64,
        spin_cycles: u64,
    ) -> Wait {
        if self.in_flight() {
            return Wait::Sweep;
        }
        let fallback_tsc = sweep_tsc.saturating_add(fallback_cycles);
        let (until_tsc, reason) = if self.next_deadline_tsc < fallback_tsc {
            (self.next_deadline_tsc, WakeReason::Deadline)
        } else {
            (fallback_tsc, WakeReason::Fallback)
        };
        if until_tsc <= end_tsc.saturating_add(spin_cycles) {
            Wait::Sweep
        } else {
            Wait::Sleep { until_tsc, reason }
        }
    }

    /// Publishes the engine's counters in `counters`, for the metrics exporter.
    pub fn set_counters(&mut self, counters: Arc<EngineCounters>) {
        self.counters = counters;
    }

    /// The earliest time after the last sweep at which a sweep may act with no input changed:
    /// a revocation's deadline, a re-signal, a timer of a VM with no core, the end of a hold.
    /// `u64::MAX` if there is none. Inputs other VMs, the VMM or `scx_pylon` change aren't
    /// deadlines (spec 11 §3.1).
    #[inline]
    pub fn next_deadline_tsc(&self) -> u64 {
        self.next_deadline_tsc
    }

    /// Whether a handoff is in flight after the last sweep: a core being revoked, an assigned
    /// vCPU not yet seen running, or a donor still being signalled after its core moved on. The
    /// engine sweeps without pause while this holds (spec 11 §3.2).
    pub fn in_flight(&self) -> bool {
        (0..MAX_PCPUS).any(|pcpu| {
            self.managed_pcpus[pcpu]
                && (matches!(self.core_states[pcpu], CoreState::Revoking { .. })
                    || self.wake_pending_tsc[pcpu] != 0
                    || self.wake_signalled_tsc[pcpu] != 0)
        }) || self
            .orphan_signalled_tsc
            .iter()
            .any(|vm| vm.iter().any(|&tsc| tsc != 0))
    }

    /// Notes `tsc` as a time at which a later sweep may act with no input changed. Only a time
    /// still ahead counts: one already passed was acted on, or waits on an input.
    #[inline]
    fn note_deadline(&mut self, tsc: u64, now_tsc: u64) {
        if tsc > now_tsc && tsc < self.next_deadline_tsc {
            self.next_deadline_tsc = tsc;
        }
    }

    /// Writes to VMs' `eventfd`s under `watch`, which `run` binds to the engine thread.
    pub fn set_write_watch(&mut self, watch: Arc<WriteWatch>) {
        self.write_watch = Some(watch);
    }

    /// Runs `write`, a write to one of `vm`'s `eventfd`s, under the write watch if any.
    fn write_vm_fd(
        &self,
        vm: &VmHandle,
        write: impl Fn() -> Result<(), Error>,
    ) -> Result<(), Error> {
        match &self.write_watch {
            Some(watch) => watch.write(vm, write),
            None => write(),
        }
    }

    /// Sets a core's state, for the VMs' current registrations.
    pub fn set_core_state(&mut self, pcpu_id: usize, state: CoreState) {
        if pcpu_id < MAX_PCPUS {
            let vms = self.vm_snapshot.load();
            let registration = |vm_id| {
                vms.iter()
                    .find(|vm| vm.vm_id() == vm_id)
                    .map_or(0, VmHandle::registration)
            };
            match state {
                CoreState::Idle => {}
                CoreState::Assigned { vm_id, .. } => {
                    self.core_registration[pcpu_id] = registration(vm_id);
                }
                CoreState::Revoking {
                    donor_vm_id,
                    recipient_vm_id,
                    ..
                } => {
                    self.core_registration[pcpu_id] = registration(donor_vm_id);
                    self.recipient_registration[pcpu_id] = registration(recipient_vm_id);
                }
            }
            self.core_states[pcpu_id] = state;
            self.core_last_metered_tsc[pcpu_id] = 0;
            self.woken_grant_tsc[pcpu_id] = 0;
        }
    }

    /// Returns a reference to the underlying `PcpuOwnerTable`.
    #[inline]
    pub fn pcpu_owners(&self) -> &Arc<PcpuOwnerTable> {
        &self.pcpu_owners
    }

    /// Sets the host CPU the polling loop pins itself to in [`Self::run`].
    pub fn set_engine_cpu(&mut self, cpu: usize) {
        self.engine_cpu = cpu;
    }

    /// Sets how long a donor has to park after a revocation request before it is signalled
    /// (`grace_us`), and how long after the first signal its core is handed over anyway
    /// (`force_handoff_us`).
    pub fn set_revocation_timing(&mut self, grace_us: u64, force_handoff_us: u64) {
        self.revoke_grace_us = grace_us;
        self.force_handoff_us = force_handoff_us;
    }

    /// Pins the calling thread to the engine CPU and runs the real-time polling loop until `stop`
    /// is set.
    pub fn run(&mut self, stop: &AtomicBool) -> Result<(), Error> {
        let pinned = match pin_current_thread_to_core(self.engine_cpu) {
            Ok(()) => true,
            Err(err) => {
                warn!("Plane 2 could not pin to CPU {}: {err}", self.engine_cpu);
                false
            }
        };
        // Owning its CPU keeps the engine there under `scx_pylon`: otherwise, each time its slice
        // ends, a queued vCPU thread takes the CPU for a whole slice (20 ms), and no sweeps run.
        let owns_cpu =
            pinned && self.engine_cpu < MAX_PCPUS && !self.managed_pcpus[self.engine_cpu];
        if owns_cpu {
            // SAFETY: `gettid` takes no arguments and can't fail.
            let tid = unsafe { libc::gettid() } as u32;
            self.pcpu_owners
                .write_owner(self.engine_cpu, tid, PcpuOwnerFlags::HOST.bits());
        }
        if let Some(watch) = &self.write_watch {
            watch.bind_current_thread();
        }
        let sweep_cycles = ns_to_cycles(SWEEP_INTERVAL_NS, self.host_tsc_khz);
        info!(
            "Plane 2 (Matrix Engine) started (cpu={}, timed_wait={}, sweep={sweep_cycles} ticks)",
            self.engine_cpu, self.has_timed_wait
        );

        let mut adaptive = self.start_adaptive();
        let mut stats = SweepStats::new(read_tsc(), self.host_tsc_khz);
        while !stop.load(Ordering::Relaxed) {
            if let Some(adaptive) = &mut adaptive {
                self.sync_doorbells(adaptive);
            }
            let now_tsc = read_tsc();
            let end_tsc = self.timed_sweep(now_tsc, &mut stats);
            let Some(adaptive) = &mut adaptive else {
                pause_cycles(now_tsc, sweep_cycles, self.has_timed_wait);
                continue;
            };
            let (fallback, spin) = (adaptive.fallback_cycles, adaptive.spin_cycles);
            if adaptive.linger_cycles > 0 && self.in_flight() {
                adaptive.linger_until_tsc = end_tsc.saturating_add(adaptive.linger_cycles);
            }
            let mut sweep_end = end_tsc;
            let mut wait = self
                .plan_wait(now_tsc, end_tsc, fallback, spin)
                .linger(end_tsc, adaptive.linger_until_tsc);
            if matches!(wait, Wait::Sleep { .. }) && !adaptive.waiting {
                // Announce the sleep, then sweep once more: a VMM that published a state
                // before it saw the announcement is seen by this sweep (spec 11 §3.8).
                self.set_waiting(adaptive, true);
                // Records that came while the engine swept are acted on: drop them, so they
                // don't wake it, and the next wake-up times only the records it slept through.
                if let Some(events) = &self.engine_events {
                    events.drain();
                }
                let arm_tsc = read_tsc();
                sweep_end = self.timed_sweep(arm_tsc, &mut stats);
                wait = self.plan_wait(arm_tsc, sweep_end, fallback, spin);
            }
            match wait {
                Wait::Sweep => {
                    if adaptive.waiting {
                        self.set_waiting(adaptive, false);
                    }
                    pause_cycles(now_tsc, sweep_cycles, self.has_timed_wait);
                }
                Wait::Sleep { until_tsc, reason } => {
                    let khz = self.host_tsc_khz;
                    let rung = adaptive
                        .sleeper
                        .sleep(cycles_to_ns(until_tsc.saturating_sub(sweep_end), khz));
                    let woke_tsc = read_tsc();
                    let woke_ns = monotonic_ns();
                    let slept = cycles_to_ns(woke_tsc.saturating_sub(sweep_end), khz);
                    let drained = if rung {
                        adaptive.sleeper.drain()
                    } else {
                        Drained::default()
                    };
                    let events = match &self.engine_events {
                        Some(events) if drained.other => events.drain(),
                        _ => EngineEventsDrained::default(),
                    };
                    if let Some(sent_ns) = events.earliest_ns {
                        self.counters
                            .event_latency
                            .record(woke_ns.saturating_sub(sent_ns) / 1000);
                    }
                    let woken = events.records > 0;
                    if drained.doorbells > 0 || woken {
                        adaptive.linger_until_tsc = woke_tsc.saturating_add(adaptive.linger_cycles);
                    }
                    if drained.doorbells > 0 {
                        self.counters
                            .record_sleep(slept, WakeReason::Doorbell, None);
                    } else if woken {
                        self.counters.record_sleep(slept, WakeReason::Bpf, None);
                    } else {
                        let late = cycles_to_ns(woke_tsc.saturating_sub(until_tsc), khz) / 1000;
                        self.counters.record_sleep(slept, reason, Some(late));
                    }
                }
            }
        }
        stats.publish(&self.counters);
        if let Some(adaptive) = &mut adaptive {
            self.set_waiting(adaptive, false);
        }
        if owns_cpu {
            self.pcpu_owners.write_owner(self.engine_cpu, 0, 0);
        }
        Ok(())
    }

    /// Runs one sweep at `now_tsc`, counts it in `stats`, and returns when it ended.
    fn timed_sweep(&mut self, now_tsc: u64, stats: &mut SweepStats) -> u64 {
        self.poll_once(now_tsc);
        let end_tsc = read_tsc();
        stats.record(now_tsc, end_tsc, &self.counters);
        end_tsc
    }

    /// Keeps the sleeper's set to the doorbells of the VMs in the current snapshot, and their
    /// `engine_waiting` to `adaptive.waiting`. Only does anything after Plane 1 published a
    /// new snapshot.
    fn sync_doorbells(&self, adaptive: &mut Adaptive) {
        let current = self.vm_snapshot.load();
        if adaptive
            .synced
            .as_ref()
            .is_some_and(|synced| Arc::ptr_eq(synced, &current))
        {
            return;
        }
        // The old snapshot still holds the old doorbells open, so these are the same files.
        for fd in adaptive.registered.drain(..) {
            adaptive.sleeper.remove(fd);
        }
        for vm in current.iter() {
            if let Some(doorbell) = vm.engine_doorbell() {
                match adaptive.sleeper.add(doorbell) {
                    Ok(()) => adaptive.registered.push(doorbell.as_raw_fd()),
                    Err(err) => warn!(
                        "Plane 2 can't wait on VM {}'s doorbell ({err}); its changes are \
                         noticed by the fallback sweep",
                        vm.vm_id()
                    ),
                }
            }
            vm.set_engine_waiting(adaptive.waiting);
        }
        if adaptive.waiting {
            fence(Ordering::SeqCst);
        }
        adaptive.synced = Some(Arc::clone(&current));
    }

    /// Tells every VM whether the engine may sleep (spec 11 §3.5). Setting it is followed by a
    /// full fence, so the sweeps after it see any state a VMM published before reading it.
    fn set_waiting(&self, adaptive: &mut Adaptive, waiting: bool) {
        adaptive.waiting = waiting;
        if let Some(events) = &self.engine_events {
            events.set_waiting(waiting);
        }
        if let Some(synced) = &adaptive.synced {
            for vm in synced.iter() {
                vm.set_engine_waiting(waiting);
            }
        }
        if waiting {
            fence(Ordering::SeqCst);
        }
    }

    /// Prepares the adaptive mode on the engine thread, if it is set: the sleeper, the CPU's
    /// resume latency limit, `SCHED_FIFO` and the timer slack (spec 11 §3.9). Without a sleeper
    /// the engine polls; the other settings only make wake-ups slower if they fail.
    fn start_adaptive(&self) -> Option<Adaptive> {
        let EngineMode::Adaptive {
            fallback_us,
            spin_us,
            linger_us,
            resume_latency_us,
        } = self.mode
        else {
            return None;
        };
        let sleeper = match EngineSleeper::new() {
            Ok(sleeper) => sleeper,
            Err(err) => {
                warn!("Plane 2 can't sleep ({err}); it polls instead");
                return None;
            }
        };
        if let Some(events) = &self.engine_events
            && let Err(err) = sleeper.add_other(events.fd())
        {
            warn!(
                "Plane 2 can't wait on scx_pylon's events ({err}); the fallback sweep covers them"
            );
        }
        let resume_limit = if resume_latency_us > 0 {
            ResumeLatencyLimit::set(self.engine_cpu, resume_latency_us)
                .inspect_err(|err| {
                    warn!(
                        "Plane 2 could not limit CPU {}'s resume latency: {err}",
                        self.engine_cpu
                    );
                })
                .ok()
        } else {
            None
        };
        if let Err(err) = wait::set_realtime() {
            warn!("Plane 2 could not run at SCHED_FIFO: {err}");
        }
        if let Err(err) = wait::set_min_timer_slack() {
            warn!("Plane 2 could not set its timer slack: {err}");
        }
        info!(
            "Plane 2 is adaptive: it sleeps when nothing is in flight, for at least {spin_us} us \
             and at most {fallback_us} us after a sweep, and not within {linger_us} us of a \
             handoff or an event"
        );
        let khz = self.host_tsc_khz;
        Some(Adaptive {
            waiting: false,
            synced: None,
            registered: Vec::with_capacity(MAX_TRACKED_VMS),
            sleeper,
            fallback_cycles: Self::us_to_cycles(fallback_us, khz),
            spin_cycles: Self::us_to_cycles(spin_us, khz),
            linger_cycles: Self::us_to_cycles(linger_us, khz),
            linger_until_tsc: 0,
            _resume_limit: resume_limit,
        })
    }

    /// Selects a parked vCPU (`VCPU_STATE_PARKED`) for `vm`, checking `stranded_work_bitmap`
    /// first via `trailing_zeros()` (`tzcnt`).
    ///
    /// In a VM that parks in the VMM, the vCPU parked longest goes next, of those whose timer is
    /// due at `now_tsc` (`park_timer_deadline_tsc`) if `due_timer_only`. Otherwise, one without
    /// a due timer may go before one with: it may hold a lock the other spins on. In a VM that
    /// parks in KVM, the lowest-numbered one goes, those with a due timer first.
    #[inline]
    pub fn select_parked_vcpu(vm: &VmHandle, now_tsc: u64, due_timer_only: bool) -> Option<u8> {
        if let Some(vcpu) = Self::take_stranded_vcpu(vm) {
            return Some(vcpu);
        }
        if !vm.wake_by_signal() {
            return Self::longest_parked_vcpu(vm, now_tsc, due_timer_only);
        }

        let host_page = vm.host_page();
        let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
        let mut first_parked = None;
        let mut idx = 0usize;
        while idx < num_vcpus {
            if Self::is_unassigned_parked(&host_page.vcpus[idx]) {
                if Self::park_timer_due(&host_page.vcpus[idx], now_tsc) {
                    return Some(idx as u8);
                }
                first_parked = first_parked.or(Some(idx as u8));
            }
            idx += 1;
        }
        first_parked
    }

    /// The free vCPU of `vm` parked longest, of those whose timer is due at `now_tsc` if
    /// `due_timer_only`. Of two parked at the same time, one with a due timer goes first.
    fn longest_parked_vcpu(vm: &VmHandle, now_tsc: u64, due_timer_only: bool) -> Option<u8> {
        let host_page = vm.host_page();
        let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
        let mut longest: Option<((u64, bool), u8)> = None;
        let mut idx = 0usize;
        while idx < num_vcpus {
            let slot = &host_page.vcpus[idx];
            let due = Self::park_timer_due(slot, now_tsc);
            if Self::is_unassigned_parked(slot) && (due || !due_timer_only) {
                // The guest can write this, which only reorders its own vCPUs.
                let parked_at = vm.shared_page().vcpus[idx]
                    .last_yield_tsc
                    .load(Ordering::Relaxed);
                if longest.is_none_or(|(best, _)| (parked_at, !due) < best) {
                    longest = Some(((parked_at, !due), idx as u8));
                }
            }
            idx += 1;
        }
        longest.map(|(_, vcpu)| vcpu)
    }

    /// Takes the lowest free parked vCPU of `vm` with guest tasks queued behind it
    /// (`stranded_work_bitmap`) and clears its bit. The guest counts those tasks as
    /// runnable, and they can't run until that vCPU gets a core.
    #[inline]
    fn take_stranded_vcpu(vm: &VmHandle) -> Option<u8> {
        let page = vm.shared_page();
        let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
        let mut bitmap = page.telemetry.stranded_work_bitmap.load(Ordering::Acquire);

        while bitmap != 0 {
            let vcpu_idx = bitmap.trailing_zeros() as usize;
            let bit = 1u64 << vcpu_idx;
            if vcpu_idx < num_vcpus && Self::is_unassigned_parked(&vm.host_page().vcpus[vcpu_idx]) {
                page.telemetry
                    .stranded_work_bitmap
                    .fetch_and(!bit, Ordering::AcqRel);
                return Some(vcpu_idx as u8);
            }
            bitmap &= !bit;
        }
        None
    }

    /// Whether the guest timer that was armed when `slot`'s vCPU parked is due. A parked
    /// vCPU's timer interrupt can't fire until the vCPU gets a core again.
    #[inline]
    fn park_timer_due(slot: &PylonHostVcpuSlot, now_tsc: u64) -> bool {
        let deadline = slot.park_timer_deadline_tsc.load(Ordering::Relaxed);
        deadline != 0 && now_tsc >= deadline
    }

    /// How many of `vm`'s unassigned parked vCPUs have a timer due at `now_tsc`.
    #[inline]
    fn due_park_timers(vm: &VmHandle, now_tsc: u64) -> u32 {
        let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
        vm.host_page().vcpus[..num_vcpus]
            .iter()
            .filter(|host| Self::is_unassigned_parked(host) && Self::park_timer_due(host, now_tsc))
            .count() as u32
    }

    /// The earliest park timer of `vm`'s unassigned parked vCPUs still ahead of `now_tsc`.
    fn next_park_timer(vm: &VmHandle, now_tsc: u64) -> Option<u64> {
        let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
        vm.host_page().vcpus[..num_vcpus]
            .iter()
            .filter(|host| Self::is_unassigned_parked(host))
            .map(|host| host.park_timer_deadline_tsc.load(Ordering::Relaxed))
            .filter(|&deadline| deadline > now_tsc)
            .min()
    }

    /// A vCPU of `vm` that runs without a core: one the VMM started running
    /// (`initial_active_vcpus`, or every vCPU after `pylond` restarts) and that no revocation or
    /// boot park is taking off its CPU. Its thread runs on CPUs `pylond` doesn't manage, outside
    /// every VM's cores, until it gets a core of its own.
    #[inline]
    fn unassigned_running_vcpu(vm: &VmHandle) -> Option<u8> {
        let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
        vm.host_page().vcpus[..num_vcpus]
            .iter()
            .position(|slot| {
                slot.state.load(Ordering::Acquire) == VCPU_STATE_RUNNING
                    && slot.assigned_pcpu.load(Ordering::Acquire) == PCPU_UNASSIGNED
                    && slot.revoke_requested.load(Ordering::Acquire) == 0
                    && slot.park_on_boot.load(Ordering::Acquire) == 0
                    && slot.host_tid.load(Ordering::Acquire) != 0
            })
            .map(|idx| idx as u8)
    }

    /// A vCPU is free to receive a core when it is parked and no core is on its way to it.
    /// `pylond` doesn't write `state` (`spec/06-guest-kick-path.md` §3), so a vCPU that was just
    /// assigned stays `PARKED` until its thread wakes; `assigned_pcpu` tells the two apart.
    #[inline]
    fn is_unassigned_parked(slot: &PylonHostVcpuSlot) -> bool {
        slot.state.load(Ordering::Acquire) == VCPU_STATE_PARKED
            && slot.assigned_pcpu.load(Ordering::Acquire) == PCPU_UNASSIGNED
            // A vCPU whose thread hasn't started has no thread to run on a core: one past
            // `boot_vcpus` that was never hot-plugged (spec 06 §7).
            && slot.host_tid.load(Ordering::Acquire) != 0
    }

    /// Whether to re-send a kick signal first sent (or due) at `first_tsc` and last sent at
    /// `last_tsc`. The interval is the time since `first_tsc`, at least `REVOKE_RESIGNAL_US` and
    /// at most `REVOKE_RESIGNAL_MAX_US`, so it doubles with each signal.
    #[inline]
    fn resignal_due(first_tsc: u64, last_tsc: u64, now_tsc: u64, tsc_khz: u64) -> bool {
        Self::resignal_due_from(REVOKE_RESIGNAL_US, first_tsc, last_tsc, now_tsc, tsc_khz)
    }

    /// Whether a signal is due again, `min_us` after the first one and then at an interval that
    /// doubles, up to `REVOKE_RESIGNAL_MAX_US`.
    fn resignal_due_from(
        min_us: u64,
        first_tsc: u64,
        last_tsc: u64,
        now_tsc: u64,
        tsc_khz: u64,
    ) -> bool {
        now_tsc >= Self::resignal_at(min_us, first_tsc, last_tsc, tsc_khz)
    }

    /// When a signal first sent at `first_tsc` and last at `last_tsc` is due again
    /// (`resignal_due_from`).
    fn resignal_at(min_us: u64, first_tsc: u64, last_tsc: u64, tsc_khz: u64) -> u64 {
        let interval = last_tsc.saturating_sub(first_tsc).clamp(
            Self::us_to_cycles(min_us, tsc_khz),
            Self::us_to_cycles(REVOKE_RESIGNAL_MAX_US.max(min_us), tsc_khz),
        );
        last_tsc.saturating_add(interval)
    }

    /// Whether `slot`'s thread has left `KVM_RUN` since a signal sent when its `kvm_run_seq` was
    /// `signalled_seq`, and hasn't entered it again. Another signal would only interrupt the
    /// VMM, which acts on the request before it enters again; once it does, the signal is due at
    /// once. Never true with a VMM that doesn't count, whose `kvm_run_seq` stays 0.
    #[inline]
    fn left_guest_since(slot: &PylonHostVcpuSlot, signalled_seq: u32) -> bool {
        let seq = slot.kvm_run_seq.load(Ordering::Acquire);
        seq != signalled_seq && seq.is_multiple_of(2)
    }

    /// Converts microseconds to TSC cycles at `tsc_khz`.
    #[inline]
    fn us_to_cycles(usec: u64, tsc_khz: u64) -> u64 {
        tsc_khz.saturating_mul(usec) / 1000
    }

    /// Gives `pcpu` to `vcpu` of `vm`: publishes the owner, records the assignment, and wakes
    /// the vCPU thread. The VMM moves the vCPU from `PARKED` to `RUNNING` when it wakes. A vCPU
    /// that already runs isn't woken: the VMM doesn't drain the wake `eventfd` when a vCPU
    /// parks, so the wake would end its next park at once. `scx_pylon` moves its thread to
    /// `pcpu` the next time it is queued.
    fn assign_pcpu(&mut self, pcpu: usize, vm: &VmHandle, vcpu: u8, now_tsc: u64) {
        let host = &vm.host_page().vcpus[vcpu as usize];
        let tid = host.host_tid.load(Ordering::Acquire);
        let running = host.state.load(Ordering::Acquire) == VCPU_STATE_RUNNING;
        // `scx_pylon` finds the CPUs a VM owns by the slot in the flags (spec 08 §4.3).
        let vm_slot = vm.vm_slot();
        let flags = if vm_slot == VM_SLOT_NONE {
            0
        } else {
            (u32::from(vm_slot) + 1) << scx_pylon::PCPU_OWNER_SLOT_SHIFT
        };
        self.pcpu_owners.write_owner(pcpu, tid, flags);
        let _ = self.pcpu_owners.kick(pcpu);
        self.core_registration[pcpu] = vm.registration();
        let rotated = matches!(self.core_states[pcpu], CoreState::Revoking { donor_vm_id, .. }
            if donor_vm_id == vm.vm_id());
        if !rotated {
            self.assigned_tsc[pcpu] = now_tsc;
        }
        self.vcpu_assigned_tsc[pcpu] = now_tsc;
        self.assigned_yield_count[pcpu] = host.yield_count.load(Ordering::Acquire);
        self.assigned_running[pcpu] = running;
        vm.set_assigned_pcpu(vcpu as usize, pcpu as u8);
        if !running {
            let _ = self.write_vm_fd(vm, || vm.wake_vcpu(vcpu as usize));
        }
        // A vCPU parked inside KVM only sees the wake `eventfd` after an exit
        // (`spec/08-park-in-kvm.md` §3.3).
        self.wake_signalled_tsc[pcpu] = 0;
        self.wake_first_signal_tsc[pcpu] = 0;
        self.wake_signalled_seq[pcpu] = host.kvm_run_seq.load(Ordering::Acquire);
        if !running && vm.wake_by_signal() && vm.signal_vcpu(vcpu as usize).unwrap_or(false) {
            self.wake_signalled_tsc[pcpu] = now_tsc;
            self.wake_first_signal_tsc[pcpu] = now_tsc;
        }

        self.core_states[pcpu] = CoreState::Assigned {
            vm_id: vm.vm_id(),
            vcpu,
        };
        self.core_last_metered_tsc[pcpu] = now_tsc;
        // An adopted vCPU didn't wake, so it adds no wake or handoff latency.
        self.wake_pending_tsc[pcpu] = if running { 0 } else { now_tsc };
        self.handoff_requested_tsc[pcpu] = if running {
            0
        } else {
            self.revoke_requested_tsc[pcpu]
        };
        self.revoke_requested_tsc[pcpu] = 0;
        self.revoke_signalled_tsc[pcpu] = 0;
        self.revoke_first_signal_tsc[pcpu] = 0;
    }

    /// Records, the first sweep an assigned vCPU is seen running, the time since its core was
    /// assigned and, after a revocation, since the revocation was requested
    /// (`spec/06-guest-kick-path.md` §8 S6). The VMM writes `RUNNING` once the vCPU thread has
    /// taken the assignment; a `PARKED` vCPU with a higher `yield_count` ran and parked again.
    /// Each value is late by at most one sweep.
    fn record_wake_latencies(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        let tsc_khz = self.host_tsc_khz;
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            let assigned_tsc = self.wake_pending_tsc[pcpu];
            if assigned_tsc != 0 {
                let mut done = true;
                if let CoreState::Assigned { vm_id, vcpu } = self.core_states[pcpu]
                    && let Some(vm) = Self::find_vm(vms, vm_count, vm_id)
                {
                    let slot = &vm.host_page().vcpus[vcpu as usize];
                    let running = slot.state.load(Ordering::Acquire) != VCPU_STATE_PARKED
                        || slot.yield_count.load(Ordering::Acquire)
                            != self.assigned_yield_count[pcpu];
                    if running {
                        let to_us = |since: u64| {
                            now_tsc.saturating_sub(since).saturating_mul(1000) / tsc_khz
                        };
                        vm.record_wake_latency_us(to_us(assigned_tsc));
                        let requested_tsc = self.handoff_requested_tsc[pcpu];
                        if requested_tsc != 0 {
                            vm.record_handoff_latency_us(to_us(requested_tsc));
                        }
                    } else {
                        done = false;
                    }
                }
                if done {
                    self.wake_pending_tsc[pcpu] = 0;
                    self.handoff_requested_tsc[pcpu] = 0;
                }
            }
            pcpu += 1;
        }
    }

    /// Executes one full 3-phase arbitration sweep at timestamp `now_tsc`.
    ///
    /// Guaranteed to perform zero heap allocations, zero mutex locks, and zero blocking syscalls.
    pub fn poll_once(&mut self, now_tsc: u64) {
        let vms_guard = self.vm_snapshot.load();
        let vms: &[VmHandle] = vms_guard.as_slice();
        let vm_count = vms.len().min(MAX_TRACKED_VMS);
        self.next_deadline_tsc = u64::MAX;
        // =====================================================================
        // Phase 0: Reclaim Idled Cores & Meter Core-Microsecond Residency
        // =====================================================================
        self.reclaim_idle_assigned_cores(vms, vm_count, now_tsc);
        self.meter_core_residency(vms, vm_count, now_tsc);

        // =====================================================================
        // Phase 1: Demand & Zero-Core Wakeup Evaluation
        // =====================================================================
        self.evaluate_demand_phase1(vms, vm_count, now_tsc);

        // =====================================================================
        // Phase 2: Progress In-Flight Revocations
        // =====================================================================
        self.progress_revocations_phase2(vms, vm_count, now_tsc);
        self.signal_orphaned_donors(vms, vm_count, now_tsc);
        self.signal_unwoken_recipients(vms, vm_count, now_tsc);
        self.record_wake_latencies(vms, vm_count, now_tsc);

        // =====================================================================
        // Phase 3: Match Hungry VMs with Idle or Donor Cores
        // =====================================================================
        self.match_hungry_vms_phase3(vms, vm_count, now_tsc);

        // Last, so the cores assigned in this sweep are already out of the masks.
        self.publish_parked_vcpus(vms, vm_count);
        self.last_poll_tsc = now_tsc;
    }

    fn reclaim_idle_assigned_cores(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            // A registration that ended gives its cores back: the VMM exited, or the VM
            // registered again, as after a live migration on this host. The new registration's
            // vCPUs were never woken for them.
            if self.managed_pcpus[pcpu]
                && let CoreState::Assigned { vm_id, vcpu } = self.core_states[pcpu]
                && Self::find_registration(vms, vm_id, self.core_registration[pcpu]).is_none()
            {
                Self::release_vcpu(vms, vm_id, vcpu, pcpu);
                self.core_states[pcpu] = CoreState::Idle;
                self.pcpu_owners.write_owner(pcpu, 0, 0);
                self.core_last_metered_tsc[pcpu] = 0;
                pcpu += 1;
                continue;
            }
            if self.managed_pcpus[pcpu]
                && let CoreState::Assigned { vm_id, vcpu } = self.core_states[pcpu]
                && let Some(vm) = Self::find_vm(vms, vm_count, vm_id)
            {
                let slot = &vm.host_page().vcpus[vcpu as usize];
                // The VMM bumps `yield_count` before publishing `PARKED`, so a parked vCPU
                // whose count moved has given the core back since it was assigned. So has one
                // that was running then: it wasn't woken, and its park may have bumped the
                // count before the assignment read it.
                if slot.state.load(Ordering::Acquire) == VCPU_STATE_PARKED
                    && slot.revoke_requested.load(Ordering::Acquire) == 0
                    && (self.assigned_running[pcpu]
                        || slot.yield_count.load(Ordering::Acquire)
                            != self.assigned_yield_count[pcpu])
                {
                    let last_tsc = self.core_last_metered_tsc[pcpu];
                    if last_tsc > 0 && now_tsc > last_tsc {
                        let tsc_khz = self.host_tsc_khz;
                        let usec = ((now_tsc - last_tsc) * 1000) / tsc_khz;
                        if usec > 0 {
                            vm.add_allocated_core_usec(usec);
                        }
                    }
                    self.core_states[pcpu] = CoreState::Idle;
                    self.pcpu_owners.write_owner(pcpu, 0, 0);
                    self.core_last_metered_tsc[pcpu] = 0;
                    vm.set_assigned_pcpu(vcpu as usize, PCPU_UNASSIGNED);
                }
            }
            pcpu += 1;
        }
    }

    fn meter_core_residency(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            if self.managed_pcpus[pcpu] {
                let vm_id = match self.core_states[pcpu] {
                    CoreState::Assigned { vm_id, .. } => Some(vm_id),
                    CoreState::Revoking { donor_vm_id, .. } => Some(donor_vm_id),
                    CoreState::Idle => None,
                };
                if let Some(vid) = vm_id {
                    let last_tsc = self.core_last_metered_tsc[pcpu];
                    if last_tsc > 0 && now_tsc > last_tsc {
                        if let Some(vm) = Self::find_vm(vms, vm_count, vid) {
                            let tsc_khz = self.host_tsc_khz;
                            let elapsed_cycles = now_tsc - last_tsc;
                            let usec = (elapsed_cycles * 1000) / tsc_khz;
                            if usec > 0 {
                                vm.add_allocated_core_usec(usec);
                                let remainder_cycles = (usec * tsc_khz) / 1000;
                                self.core_last_metered_tsc[pcpu] = last_tsc + remainder_cycles;
                            }
                        } else {
                            self.core_last_metered_tsc[pcpu] = now_tsc;
                        }
                    } else if last_tsc == 0 {
                        self.core_last_metered_tsc[pcpu] = now_tsc;
                    }
                } else {
                    self.core_last_metered_tsc[pcpu] = 0;
                }
            }
            pcpu += 1;
        }
    }

    fn evaluate_demand_phase1(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        let mut i = 0usize;
        while i < vm_count {
            let vm = &vms[i];
            let vm_id = vm.vm_id();
            let (assigned_cores, incoming_cores) = self.count_vm_cores(vm_id);
            let committed_cores = assigned_cores + incoming_cores;

            let page = vm.shared_page();
            let runnable = page.telemetry.runnable_threads.load(Ordering::Acquire);
            // The guest writes these on its own TSC; see `PylonSharedPage::guest_to_host_tsc`.
            let raw_head_wait =
                page.guest_to_host_tsc(page.telemetry.head_wait_tsc.load(Ordering::Relaxed));
            let head_wait = if raw_head_wait > 0 {
                now_tsc.saturating_sub(raw_head_wait)
            } else {
                0
            };

            let woken = self.track_woken_vcpus(vm, committed_cores > 0, now_tsc);
            let woken_grants = self.count_woken_grants(vm, now_tsc);
            // A long wake waits like the head of the guest's run queue.
            let head_wait = head_wait.max(woken.longest_cycles);

            if !vm.wake_by_signal()
                && let Some(deadline) = Self::next_park_timer(vm, now_tsc)
            {
                self.note_deadline(deadline, now_tsc);
            }

            let mut zero_core_wakeup = false;
            if committed_cores == 0 {
                let next_timer_tsc =
                    page.guest_to_host_tsc(page.telemetry.next_timer_tsc.load(Ordering::Relaxed));
                // KVM fires the timers of a vCPU parked inside it, which then runs without a
                // core (`spec/08-park-in-kvm.md` §3.2). A due timer needs no core, and the
                // deadline the VMM recorded at the park stays due until the vCPU gets one: the
                // guest re-arms its timer without the VMM seeing it.
                let timer_expired = !vm.wake_by_signal()
                    && ((next_timer_tsc != 0 && now_tsc >= next_timer_tsc)
                        || Self::due_park_timers(vm, now_tsc) > 0);
                if !vm.wake_by_signal() {
                    self.note_deadline(next_timer_tsc, now_tsc);
                }
                let rx_cons = page.telemetry.rx_ring_cons_idx.load(Ordering::Relaxed);
                let rx_pending = vm.host_rx_doorbell() > rx_cons;
                // With no core, a woken vCPU runs on CPUs other VMs may own. A short wake (a
                // tick or an IPI, then a halt) costs them less than a forced preemption would,
                // so only a long one wakes the VM (spec 08 §4.2).
                if timer_expired || rx_pending || woken.long > 0 {
                    zero_core_wakeup = true;
                }
            }

            let desired_cores = if zero_core_wakeup {
                runnable.max(1).clamp(vm.min_cores().max(1), vm.max_cores())
            } else if runnable > 0 {
                runnable.clamp(vm.min_cores(), vm.max_cores())
            } else {
                // `min_cores` is a floor under demand, not a reservation: an idle VM wants no
                // core, so it can scale to zero.
                0
            };
            // Each long wake asks for one more core: `runnable_threads` may not show its work.
            let desired_cores = if woken.long > 0 {
                desired_cores.max((committed_cores + woken.long).min(vm.max_cores()))
            } else {
                desired_cores
            };
            // A core given to a woken vCPU stays wanted until the guest agent reports again,
            // or for `WOKEN_GRANT_HOLD_US`, and one that a VM parking in the VMM got for a timer
            // for `TIMER_GRANT_HOLD_US`. Once it has the core, the vCPU no longer counts as
            // woken, and `runnable_threads` doesn't show its work before that report: without
            // this, the VM would want no core and give it back in the next sweep, before the
            // vCPU ran on it.
            let desired_cores = desired_cores.max(woken_grants);

            // A woken vCPU that shares its VM's cores waits for its turn on each wake, and a
            // short wake never asks for a core of its own: a VM whose vCPUs wake often (IPIs
            // between its tasks) would then run them on one core for as long as its demand stays
            // low, while other cores idle or sit with VMs that want none (#52). Such a core costs
            // no other VM anything it asked for, so each woken vCPU may take one, but only a
            // spare one.
            let spare_only =
                committed_cores > 0 && desired_cores <= committed_cores && woken.now > 0;
            let desired_cores = if spare_only {
                (committed_cores + woken.now).min(vm.max_cores())
            } else {
                desired_cores
            };

            let urgency = if spare_only {
                // After every VM with real demand.
                0
            } else if zero_core_wakeup {
                u64::MAX
            } else if desired_cores > committed_cores {
                let base_wait = head_wait.max(1);
                let weighted = base_wait.saturating_mul(u64::from(vm.priority_weight()));
                if committed_cores < vm.min_cores() {
                    weighted.saturating_add(1u64 << 60)
                } else {
                    weighted
                }
            } else {
                head_wait.saturating_mul(u64::from(vm.priority_weight()))
            };

            self.eval_buf[i] = VmDemandEval {
                vm_idx: i,
                vm_id,
                min_cores: vm.min_cores(),
                assigned_cores,
                incoming_cores,
                desired_cores,
                urgency,
                zero_core_wakeup,
                spare_only,
            };
            i += 1;
        }
    }

    fn progress_revocations_phase2(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            if !self.managed_pcpus[pcpu] {
                pcpu += 1;
                continue;
            }

            if let CoreState::Revoking {
                donor_vm_id,
                donor_vcpu,
                recipient_vm_id,
                recipient_vcpu,
                deadline_tsc,
            } = self.core_states[pcpu]
            {
                let donor_vm =
                    Self::find_registration(vms, donor_vm_id, self.core_registration[pcpu]);
                let recipient_vm = Self::find_registration(
                    vms,
                    recipient_vm_id,
                    self.recipient_registration[pcpu],
                );

                if let (Some(donor), Some(recipient)) = (donor_vm, recipient_vm) {
                    let donor_slot = &donor.host_page().vcpus[donor_vcpu as usize];
                    let tsc_khz = self.host_tsc_khz;
                    let signalled_tsc = self.revoke_signalled_tsc[pcpu];
                    let first_signal_tsc = self.revoke_first_signal_tsc[pcpu];
                    // Only the VMM writes `PARKED`, once the donor thread has left `KVM_RUN`
                    // (`spec/06-guest-kick-path.md` §3), and it bumps `yield_count` first. A
                    // `PARKED` donor with the old count hasn't run since it was assigned.
                    let parked = donor_slot.state.load(Ordering::Acquire) == VCPU_STATE_PARKED
                        && donor_slot.yield_count.load(Ordering::Acquire)
                            != self.revoke_yield_count[pcpu];

                    if !parked && now_tsc >= deadline_tsc {
                        // Interrupt the donor's `KVM_RUN` so the VMM force-parks it, and repeat
                        // in case a signal lands while the thread is outside `KVM_RUN`.
                        if signalled_tsc == 0 {
                            donor.record_forced_preempt();
                            self.revoke_first_signal_tsc[pcpu] = now_tsc;
                        }
                        if signalled_tsc == 0
                            || (Self::resignal_due(
                                first_signal_tsc,
                                signalled_tsc,
                                now_tsc,
                                tsc_khz,
                            ) && !Self::left_guest_since(
                                donor_slot,
                                self.revoke_signalled_seq[pcpu],
                            ))
                        {
                            self.revoke_signalled_seq[pcpu] =
                                donor_slot.kvm_run_seq.load(Ordering::Acquire);
                            let _ = donor.signal_vcpu(donor_vcpu as usize);
                            self.revoke_signalled_tsc[pcpu] = now_tsc;
                        }
                    }

                    let hand_over = if parked {
                        if signalled_tsc == 0 {
                            donor.record_cooperative_yield();
                        }
                        let requested_tsc = self.revoke_requested_tsc[pcpu];
                        if requested_tsc != 0 && now_tsc > requested_tsc {
                            donor.record_park_latency_us(
                                (now_tsc - requested_tsc).saturating_mul(1000) / tsc_khz,
                            );
                        }
                        true
                    } else if first_signal_tsc != 0
                        && now_tsc
                            >= first_signal_tsc
                                .saturating_add(Self::us_to_cycles(self.force_handoff_us, tsc_khz))
                    {
                        // The donor still hasn't parked; give the core away regardless and let
                        // `scx_pylon` preempt the donor thread. It parks at its next exit.
                        donor.record_handoff_without_park();
                        true
                    } else {
                        false
                    };

                    if !hand_over {
                        if now_tsc < deadline_tsc {
                            self.note_deadline(deadline_tsc, now_tsc);
                        } else {
                            let first = self.revoke_first_signal_tsc[pcpu];
                            let resignal = Self::resignal_at(
                                REVOKE_RESIGNAL_US,
                                first,
                                self.revoke_signalled_tsc[pcpu],
                                tsc_khz,
                            );
                            self.note_deadline(resignal, now_tsc);
                            let force = first
                                .saturating_add(Self::us_to_cycles(self.force_handoff_us, tsc_khz));
                            self.note_deadline(force, now_tsc);
                        }
                    }

                    if hand_over {
                        donor.set_assigned_pcpu(donor_vcpu as usize, PCPU_UNASSIGNED);
                        self.assign_pcpu(pcpu, recipient, recipient_vcpu, now_tsc);

                        if let Some(eval_idx) = self.find_eval_idx(vm_count, recipient_vm_id) {
                            self.eval_buf[eval_idx].incoming_cores =
                                self.eval_buf[eval_idx].incoming_cores.saturating_sub(1);
                            self.eval_buf[eval_idx].assigned_cores += 1;
                        }
                    }
                } else {
                    // One side is gone: drop the revocation and release both vCPUs so they can
                    // be matched again. A donor that hasn't parked yet still does
                    // (`signal_orphaned_donors`).
                    Self::release_vcpu(vms, donor_vm_id, donor_vcpu, pcpu);
                    Self::release_vcpu(vms, recipient_vm_id, recipient_vcpu, pcpu);
                    self.core_states[pcpu] = CoreState::Idle;
                    self.pcpu_owners.write_owner(pcpu, 0, 0);
                    self.core_last_metered_tsc[pcpu] = 0;
                    self.revoke_requested_tsc[pcpu] = 0;
                    self.revoke_signalled_tsc[pcpu] = 0;
                    self.revoke_first_signal_tsc[pcpu] = 0;
                }
            }
            pcpu += 1;
        }
    }

    /// Keeps signalling donors whose core was handed over before they parked (a handoff
    /// without park): such a vCPU still has `revoke_requested` set and its deadline passed, so
    /// the VMM parks it at its next exit, but a guest that doesn't exit to userspace on its own
    /// would otherwise keep running without a core. The interval grows from the deadline on,
    /// as in `resignal_due`: the core already belongs to the recipient.
    fn signal_orphaned_donors(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        let mut i = 0usize;
        while i < vm_count {
            let vm = &vms[i];
            let tsc_khz = self.host_tsc_khz;
            let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
            let mut vcpu = 0usize;
            while vcpu < num_vcpus {
                let slot = &vm.host_page().vcpus[vcpu];
                let deadline = slot.revoke_deadline_tsc.load(Ordering::Relaxed);
                // A donor still being revoked keeps its `assigned_pcpu` until the handover, and
                // boot parks (`park_on_boot`) are the control plane's to signal.
                let pending = slot.revoke_requested.load(Ordering::Acquire) == 1
                    && slot.assigned_pcpu.load(Ordering::Acquire) == PCPU_UNASSIGNED
                    && slot.park_on_boot.load(Ordering::Acquire) == 0
                    && slot.state.load(Ordering::Acquire) != VCPU_STATE_PARKED
                    && deadline != 0;
                let orphaned = pending && now_tsc >= deadline;
                let last = &mut self.orphan_signalled_tsc[i][vcpu];
                let last_seq = &mut self.orphan_signalled_seq[i][vcpu];
                if !orphaned {
                    *last = 0;
                } else if *last == 0
                    || (Self::resignal_due(deadline, *last, now_tsc, tsc_khz)
                        && !Self::left_guest_since(slot, *last_seq))
                {
                    *last_seq = slot.kvm_run_seq.load(Ordering::Acquire);
                    let _ = vm.signal_vcpu(vcpu);
                    *last = now_tsc;
                }
                let next = if orphaned {
                    Self::resignal_at(REVOKE_RESIGNAL_US, deadline, *last, tsc_khz)
                } else if pending {
                    deadline
                } else {
                    u64::MAX
                };
                self.note_deadline(next, now_tsc);
                vcpu += 1;
            }
            i += 1;
        }
    }

    /// Keeps signalling assigned vCPUs of VMs that park inside KVM while they are still
    /// `PARKED` since the assignment. A signal that lands just before the vCPU thread re-enters
    /// `KVM_RUN` interrupts nothing, and the thread would sleep in KVM with a core assigned. The
    /// signals back off from `WAKE_RESIGNAL_US`: one that lands while the VMM is still waking the
    /// vCPU only interrupts it.
    fn signal_unwoken_recipients(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            let mut unwoken = false;
            if self.managed_pcpus[pcpu]
                && let CoreState::Assigned { vm_id, vcpu } = self.core_states[pcpu]
                && let Some(vm) = Self::find_vm(vms, vm_count, vm_id)
                && vm.wake_by_signal()
            {
                let slot = &vm.host_page().vcpus[vcpu as usize];
                unwoken = slot.state.load(Ordering::Acquire) == VCPU_STATE_PARKED
                    && slot.yield_count.load(Ordering::Acquire) == self.assigned_yield_count[pcpu];
                let last = self.wake_signalled_tsc[pcpu];
                let first = self.wake_first_signal_tsc[pcpu];
                let due = last == 0
                    || (Self::resignal_due_from(
                        WAKE_RESIGNAL_US,
                        first,
                        last,
                        now_tsc,
                        self.host_tsc_khz,
                    ) && !Self::left_guest_since(slot, self.wake_signalled_seq[pcpu]));
                if unwoken && due {
                    self.wake_signalled_seq[pcpu] = slot.kvm_run_seq.load(Ordering::Acquire);
                }
                if unwoken && due && vm.signal_vcpu(vcpu as usize).unwrap_or(false) {
                    if last == 0 {
                        self.wake_first_signal_tsc[pcpu] = now_tsc;
                    }
                    self.wake_signalled_tsc[pcpu] = now_tsc;
                }
                if unwoken && self.wake_signalled_tsc[pcpu] != 0 {
                    let resignal = Self::resignal_at(
                        WAKE_RESIGNAL_US,
                        self.wake_first_signal_tsc[pcpu],
                        self.wake_signalled_tsc[pcpu],
                        self.host_tsc_khz,
                    );
                    self.note_deadline(resignal, now_tsc);
                }
            }
            if !unwoken {
                self.wake_signalled_tsc[pcpu] = 0;
                self.wake_first_signal_tsc[pcpu] = 0;
            }
            pcpu += 1;
        }
    }

    /// Reads `vm`'s `woken` mask from `scx_pylon`, keeping vCPUs that are still `PARKED` with no
    /// core assigned, records when each was first seen, and adds the woken time since the last
    /// sweep to the VM's counters, as shared time if the VM `owned` a core
    /// (`spec/08-park-in-kvm.md` §4.2).
    fn track_woken_vcpus(&mut self, vm: &VmHandle, owned: bool, now_tsc: u64) -> WokenEval {
        let slot = vm.vm_slot();
        let Some(entry) = self.vm_vcpus.entry(slot) else {
            return WokenEval::default();
        };
        if !vm.wake_by_signal() {
            return WokenEval::default();
        }
        let page = vm.host_page();
        let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
        let mut mask = entry.woken.load(Ordering::Acquire);
        if num_vcpus < MAX_VCPUS {
            mask &= (1u64 << num_vcpus) - 1;
        }
        let mut bits = mask;
        while bits != 0 {
            let vcpu = bits.trailing_zeros() as usize;
            if !Self::is_unassigned_parked(&page.vcpus[vcpu]) {
                mask &= !(1u64 << vcpu);
            }
            bits &= bits - 1;
        }

        let tsc_khz = self.host_tsc_khz;
        let demand_cycles = Self::us_to_cycles(WOKEN_DEMAND_US, tsc_khz);
        let elapsed = if self.last_poll_tsc != 0 {
            now_tsc.saturating_sub(self.last_poll_tsc)
        } else {
            0
        };
        let track = &mut self.woken[slot as usize];
        if track.vm_id != vm.vm_id() {
            *track = WokenTrack::EMPTY;
            track.vm_id = vm.vm_id();
        }

        // Time since the last sweep, for the vCPUs that were woken then and still are.
        let pending = &mut track.pending_cycles[usize::from(!owned)];
        *pending = pending
            .saturating_add(elapsed.saturating_mul(u64::from((track.mask & mask).count_ones())));
        let usec = pending.saturating_mul(1000) / tsc_khz;
        if usec > 0 {
            vm.add_woken_usec(owned, usec);
            *pending -= usec * tsc_khz / 1000;
        }

        let mut eval = WokenEval::default();
        let mut long_at = u64::MAX;
        let mut bits = mask;
        while bits != 0 {
            let vcpu = bits.trailing_zeros() as usize;
            if track.mask & (1u64 << vcpu) == 0 {
                track.since_tsc[vcpu] = now_tsc;
            }
            let woken_for = now_tsc.saturating_sub(track.since_tsc[vcpu]);
            if woken_for >= demand_cycles {
                eval.long += 1;
            } else {
                long_at = long_at.min(track.since_tsc[vcpu].saturating_add(demand_cycles));
            }
            eval.longest_cycles = eval.longest_cycles.max(woken_for);
            eval.now += 1;
            bits &= bits - 1;
        }
        track.mask = mask;
        self.note_deadline(long_at, now_tsc);
        eval
    }

    /// The vCPU of `vm` that has been woken longest and is still `PARKED` with no core assigned.
    /// It is already running, so a core for it needs no wake-up.
    fn longest_woken_vcpu(&self, vm: &VmHandle) -> Option<u8> {
        let slot = vm.vm_slot() as usize;
        let track = self.woken.get(slot)?;
        if track.vm_id != vm.vm_id() {
            return None;
        }
        let page = vm.host_page();
        let mut best: Option<(u64, u8)> = None;
        let mut bits = track.mask;
        while bits != 0 {
            let vcpu = bits.trailing_zeros() as usize;
            let since = track.since_tsc[vcpu];
            if Self::is_unassigned_parked(&page.vcpus[vcpu])
                && best.is_none_or(|(best_since, _)| since < best_since)
            {
                best = Some((since, vcpu as u8));
            }
            bits &= bits - 1;
        }
        best.map(|(_, vcpu)| vcpu)
    }

    /// Tells `scx_pylon` which vCPUs of VMs that park inside KVM are `PARKED` with no core
    /// assigned, so it keeps them on their own VM's cores when KVM wakes them
    /// (`spec/08-park-in-kvm.md` §4.3). Masks of VMs that left are cleared.
    fn publish_parked_vcpus(&mut self, vms: &[VmHandle], vm_count: usize) {
        let mut seen = 0u64;
        let mut i = 0usize;
        while i < vm_count {
            let vm = &vms[i];
            let slot = vm.vm_slot();
            if let Some(entry) = self.vm_vcpus.entry(slot) {
                let mut mask = 0u64;
                if vm.wake_by_signal() {
                    let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
                    for (vcpu, v) in vm.host_page().vcpus[..num_vcpus].iter().enumerate() {
                        if v.state.load(Ordering::Acquire) == VCPU_STATE_PARKED
                            && v.assigned_pcpu.load(Ordering::Acquire) == PCPU_UNASSIGNED
                        {
                            mask |= 1 << vcpu;
                        }
                    }
                }
                if entry.parked.load(Ordering::Relaxed) != mask {
                    entry.parked.store(mask, Ordering::Release);
                }
                if mask != 0 {
                    seen |= 1 << slot;
                }
            }
            i += 1;
        }
        let mut stale = self.parked_slots & !seen;
        while stale != 0 {
            let slot = stale.trailing_zeros() as u16;
            if let Some(entry) = self.vm_vcpus.entry(slot) {
                entry.parked.store(0, Ordering::Release);
            }
            stale &= stale - 1;
        }
        self.parked_slots = seen;
    }

    fn match_hungry_vms_phase3(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        // Insertion-sort `eval_buf[..vm_count]` in descending order of urgency (in-place, 0 allocs).
        let mut i = 1usize;
        while i < vm_count {
            let key = self.eval_buf[i];
            let mut j = i;
            while j > 0 && self.eval_buf[j - 1].urgency < key.urgency {
                self.eval_buf[j] = self.eval_buf[j - 1];
                j -= 1;
            }
            self.eval_buf[j] = key;
            i += 1;
        }

        for order_idx in 0..vm_count {
            self.match_vm(vms, vm_count, order_idx, now_tsc);
        }
        self.match_due_park_timers(vms, vm_count, now_tsc);
        self.rotate_vcpus(vms, vm_count, now_tsc);
    }

    /// Gives a spare core to each parked vCPU whose timer is due, in a VM that holds a core and
    /// has no unmet demand. A vCPU parked in the VMM can't take its timer interrupt without a
    /// core, and the task the timer would wake isn't in `runnable_threads`: nothing else would
    /// ask for the core (#195).
    ///
    /// Runs after every VM's demand, and isn't part of `desired_cores` outside this pass: the
    /// timer stays due until a core is spare, and the VM would meanwhile seem to want the cores
    /// it doesn't use.
    fn match_due_park_timers(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        for order_idx in 0..vm_count {
            let eval = self.eval_buf[order_idx];
            let vm = &vms[eval.vm_idx];
            if vm.wake_by_signal() || eval.committed_cores() == 0 || eval.needed_cores() > 0 {
                continue;
            }
            let due = Self::due_park_timers(vm, now_tsc);
            if due == 0 {
                continue;
            }
            self.eval_buf[order_idx].desired_cores =
                (eval.committed_cores() + due).min(vm.max_cores());
            self.eval_buf[order_idx].spare_only = true;
            self.match_vm(vms, vm_count, order_idx, now_tsc);
            self.eval_buf[order_idx].desired_cores = eval.desired_cores;
            self.eval_buf[order_idx].spare_only = eval.spare_only;
        }
    }

    /// Finds cores for the VM at `order_idx` of `eval_buf` until it has those it wants or none
    /// is left for it.
    fn match_vm(&mut self, vms: &[VmHandle], vm_count: usize, order_idx: usize, now_tsc: u64) {
        while self.eval_buf[order_idx].needed_cores() > 0 {
            let recipient_eval = self.eval_buf[order_idx];
            let recipient_vm = &vms[recipient_eval.vm_idx];
            // A vCPU that runs without a core first: it runs outside the managed cores
            // until it gets one. Then stranded work: those tasks wait until their vCPU runs,
            // while a woken vCPU already runs, on cores its VM owns or on others.
            let unassigned = Self::unassigned_running_vcpu(recipient_vm);
            let stranded = if unassigned.is_none() {
                Self::take_stranded_vcpu(recipient_vm)
            } else {
                None
            };
            let woken_vcpu = if unassigned.is_none() && stranded.is_none() {
                self.longest_woken_vcpu(recipient_vm)
            } else {
                None
            };
            let hold = woken_vcpu.is_some()
                || (recipient_eval.zero_core_wakeup && !recipient_vm.wake_by_signal());
            let Some(recipient_vcpu) = unassigned.or(stranded).or(woken_vcpu).or_else(|| {
                Self::select_parked_vcpu(recipient_vm, now_tsc, recipient_eval.spare_only)
            }) else {
                break;
            };

            // 1. Fast Path: Check for an Idle physical core.
            if let Some(idle_pcpu) = self.find_idle_pcpu(recipient_eval.vm_id) {
                self.assign_pcpu(idle_pcpu, recipient_vm, recipient_vcpu, now_tsc);
                self.record_woken_grant(idle_pcpu, recipient_vm, hold, now_tsc);
                self.eval_buf[order_idx].assigned_cores += 1;
                continue;
            }

            // 2. Preemption Path: Select an over-allocated or lower-urgency donor core.
            let floor_ready = Self::floor_preempt_ready(recipient_vm, now_tsc, self.host_tsc_khz);
            if recipient_eval.zero_core_wakeup && !floor_ready {
                let ready_at = recipient_vm
                    .floor_preempt_tsc()
                    .saturating_add(Self::us_to_cycles(
                        FLOOR_PREEMPT_INTERVAL_US,
                        self.host_tsc_khz,
                    ));
                self.note_deadline(ready_at, now_tsc);
            }
            let below_floor_allowed = recipient_eval.zero_core_wakeup && floor_ready;
            let Some(DonorPick {
                pcpu: donor_pcpu,
                eval_idx: donor_eval_idx,
                vcpu: donor_vcpu,
                at_floor,
                share_move,
            }) =
                self.select_donor_pcpu(vms, vm_count, recipient_eval, below_floor_allowed, now_tsc)
            else {
                break;
            };
            if at_floor {
                recipient_vm.set_floor_preempt_tsc(now_tsc);
            }
            if share_move {
                recipient_vm.set_share_gain_tsc(now_tsc.max(1));
            }

            let donor_vm = &vms[self.eval_buf[donor_eval_idx].vm_idx];
            self.start_revocation(
                donor_pcpu,
                (donor_vm, donor_vcpu),
                (recipient_vm, recipient_vcpu),
                now_tsc,
            );
            self.record_woken_grant(donor_pcpu, recipient_vm, hold, now_tsc);
            self.eval_buf[donor_eval_idx].assigned_cores = self.eval_buf[donor_eval_idx]
                .assigned_cores
                .saturating_sub(1);
            self.eval_buf[order_idx].incoming_cores += 1;
        }
    }

    /// Asks the donor vCPU to park so that `pcpu` can go to the recipient vCPU.
    fn start_revocation(
        &mut self,
        pcpu: usize,
        (donor_vm, donor_vcpu): (&VmHandle, u8),
        (recipient_vm, recipient_vcpu): (&VmHandle, u8),
        now_tsc: u64,
    ) {
        let deadline_tsc =
            now_tsc.saturating_add(Self::us_to_cycles(self.revoke_grace_us, self.host_tsc_khz));

        self.revoke_yield_count[pcpu] = donor_vm.host_page().vcpus[donor_vcpu as usize]
            .yield_count
            .load(Ordering::Acquire);
        donor_vm.request_park(donor_vcpu as usize, deadline_tsc);
        // `scx_pylon` lets the donor park without a woken vCPU's turn cutting in. The
        // handoff writes the recipient over it. The kick ends a woken vCPU's turn now:
        // a donor preempted by one waited past the forced handoff (#54).
        let (donor_tid, donor_flags) = self.pcpu_owners.read_owner(pcpu);
        self.pcpu_owners.write_owner(
            pcpu,
            donor_tid,
            donor_flags | PcpuOwnerFlags::REVOKING.bits(),
        );
        let _ = self.pcpu_owners.kick(pcpu);
        let _ = self.write_vm_fd(donor_vm, || donor_vm.kick_revoke_irqfd(donor_vcpu as usize));

        self.core_states[pcpu] = CoreState::Revoking {
            donor_vm_id: donor_vm.vm_id(),
            donor_vcpu,
            recipient_vm_id: recipient_vm.vm_id(),
            recipient_vcpu,
            deadline_tsc,
        };
        self.recipient_registration[pcpu] = recipient_vm.registration();
        // Phase 2 ran before this revocation existed.
        self.note_deadline(deadline_tsc, now_tsc);
        self.revoke_requested_tsc[pcpu] = now_tsc;
        self.revoke_signalled_tsc[pcpu] = 0;
        self.revoke_first_signal_tsc[pcpu] = 0;
        // Reserve the recipient vCPU so later matches don't pick it for another core.
        recipient_vm.set_assigned_pcpu(recipient_vcpu as usize, pcpu as u8);
    }

    /// Moves a core of each VM that parks in the VMM from the vCPU that has had one longest, once
    /// that is `VCPU_ROTATION_US`, to the vCPU parked longest. One core of a VM moves at a time.
    fn rotate_vcpus(&mut self, vms: &[VmHandle], vm_count: usize, now_tsc: u64) {
        let rotation = Self::us_to_cycles(VCPU_ROTATION_US, self.host_tsc_khz);
        for order_idx in 0..vm_count {
            let eval = self.eval_buf[order_idx];
            let vm = &vms[eval.vm_idx];
            if vm.wake_by_signal() || eval.assigned_cores == 0 || eval.incoming_cores > 0 {
                continue;
            }
            let Some((pcpu, donor_vcpu)) = self.longest_assigned_vcpu(vm) else {
                continue;
            };
            let Some(recipient_vcpu) = Self::longest_parked_vcpu(vm, now_tsc, false) else {
                continue;
            };
            let rotate_at = self.vcpu_assigned_tsc[pcpu].saturating_add(rotation);
            if now_tsc < rotate_at {
                self.note_deadline(rotate_at, now_tsc);
                continue;
            }
            self.start_revocation(pcpu, (vm, donor_vcpu), (vm, recipient_vcpu), now_tsc);
            self.record_woken_grant(pcpu, vm, false, now_tsc);
            self.eval_buf[order_idx].assigned_cores -= 1;
            self.eval_buf[order_idx].incoming_cores += 1;
        }
    }

    /// The running vCPU of `vm` that has had its core longest, and that core. A `PARKED` one
    /// hasn't woken yet, or has given the core back (see `select_donor_pcpu`).
    fn longest_assigned_vcpu(&self, vm: &VmHandle) -> Option<(usize, u8)> {
        let mut longest: Option<(u64, usize, u8)> = None;
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            if self.managed_pcpus[pcpu]
                && let CoreState::Assigned { vm_id, vcpu } = self.core_states[pcpu]
                && vm_id == vm.vm_id()
                && vm.host_page().vcpus[vcpu as usize]
                    .state
                    .load(Ordering::Acquire)
                    != VCPU_STATE_PARKED
            {
                let since = self.vcpu_assigned_tsc[pcpu];
                if longest.is_none_or(|(longest_since, ..)| since < longest_since) {
                    longest = Some((since, pcpu, vcpu));
                }
            }
            pcpu += 1;
        }
        longest.map(|(_, pcpu, vcpu)| (pcpu, vcpu))
    }

    /// Records whether `vm` is to keep `pcpu` for a while (`count_woken_grants`).
    fn record_woken_grant(&mut self, pcpu: usize, vm: &VmHandle, hold: bool, now_tsc: u64) {
        self.woken_grant_tsc[pcpu] = if hold { now_tsc.max(1) } else { 0 };
        self.woken_grant_heartbeat[pcpu] = vm
            .shared_page()
            .telemetry
            .guest_heartbeat
            .load(Ordering::Acquire);
    }

    /// How many cores `vm` has or is getting for a vCPU that was woken when it was picked, while
    /// the guest agent hasn't reported since and `WOKEN_GRANT_HOLD_US` hasn't passed. For a VM
    /// that parks in the VMM: how many it got for zero-core wakeups less than
    /// `TIMER_GRANT_HOLD_US` ago.
    fn count_woken_grants(&mut self, vm: &VmHandle, now_tsc: u64) -> u32 {
        let vm_id = vm.vm_id();
        let heartbeat = vm
            .shared_page()
            .telemetry
            .guest_heartbeat
            .load(Ordering::Acquire);
        let until_report = vm.wake_by_signal();
        let hold_us = if until_report {
            WOKEN_GRANT_HOLD_US
        } else {
            TIMER_GRANT_HOLD_US
        };
        let hold = Self::us_to_cycles(hold_us, self.host_tsc_khz);
        let mut count = 0u32;
        let mut expires = u64::MAX;
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            let granted = self.woken_grant_tsc[pcpu];
            if self.managed_pcpus[pcpu]
                && granted != 0
                && (!until_report || self.woken_grant_heartbeat[pcpu] == heartbeat)
                && now_tsc.saturating_sub(granted) < hold
            {
                let owner = match self.core_states[pcpu] {
                    CoreState::Idle => None,
                    CoreState::Assigned { vm_id, .. } => Some(vm_id),
                    CoreState::Revoking {
                        recipient_vm_id, ..
                    } => Some(recipient_vm_id),
                };
                if owner == Some(vm_id) {
                    count += 1;
                    expires = expires.min(granted.saturating_add(hold));
                }
            }
            pcpu += 1;
        }
        self.note_deadline(expires, now_tsc);
        count
    }

    #[inline]
    fn count_vm_cores(&self, vm_id: u64) -> (u32, u32) {
        let mut assigned = 0u32;
        let mut incoming = 0u32;
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            if self.managed_pcpus[pcpu] {
                match self.core_states[pcpu] {
                    CoreState::Idle => {}
                    CoreState::Assigned {
                        vm_id: owner_id, ..
                    } => {
                        if owner_id == vm_id {
                            assigned += 1;
                        }
                    }
                    CoreState::Revoking {
                        recipient_vm_id, ..
                    } => {
                        if recipient_vm_id == vm_id {
                            incoming += 1;
                        }
                    }
                }
            }
            pcpu += 1;
        }
        (assigned, incoming)
    }

    /// Returns how `vm_id` relates to the SMT siblings of `pcpu`: `None` if a sibling is
    /// assigned to, or being handed to or from, another VM (`scx_pylon` won't run the two side
    /// by side), else `Some(true)` if a sibling is already `vm_id`'s.
    #[inline]
    fn sibling_fit(&self, pcpu: usize, vm_id: u64) -> Option<bool> {
        let mut shares_core = false;
        let mut sib = pcpu;
        let mut i = 0usize;
        while i < MAX_SMT {
            sib = self.smt_next[sib] as usize;
            if sib == pcpu {
                break;
            }
            match self.core_states[sib] {
                CoreState::Idle => {}
                CoreState::Assigned { vm_id: owner, .. } => {
                    if owner != vm_id {
                        return None;
                    }
                    shares_core = true;
                }
                CoreState::Revoking {
                    donor_vm_id,
                    recipient_vm_id,
                    ..
                } => {
                    if donor_vm_id != vm_id || recipient_vm_id != vm_id {
                        return None;
                    }
                    shares_core = true;
                }
            }
            i += 1;
        }
        Some(shares_core)
    }

    /// Finds an idle managed core that `vm_id` may use, preferring one whose SMT sibling the VM
    /// already holds so that whole cores stay free for other VMs.
    #[inline]
    fn find_idle_pcpu(&self, vm_id: u64) -> Option<usize> {
        let mut found = None;
        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            if self.managed_pcpus[pcpu] && self.core_states[pcpu] == CoreState::Idle {
                match self.sibling_fit(pcpu, vm_id) {
                    Some(true) => return Some(pcpu),
                    Some(false) if found.is_none() => found = Some(pcpu),
                    _ => {}
                }
            }
            pcpu += 1;
        }
        found
    }

    /// Whether `vm`, woken from zero cores, may take a core from a donor at its `min_cores`:
    /// at most once per `FLOOR_PREEMPT_INTERVAL_US`.
    #[inline]
    fn floor_preempt_ready(vm: &VmHandle, now_tsc: u64, tsc_khz: u64) -> bool {
        let last = vm.floor_preempt_tsc();
        last == 0
            || now_tsc
                >= last.saturating_add(Self::us_to_cycles(FLOOR_PREEMPT_INTERVAL_US, tsc_khz))
    }

    /// Selects the best donor core to preempt for `recipient`, preferring donor vCPUs with
    /// `in_critical_section == 0`. A donor at its `min_cores` is eligible only if
    /// `below_floor_allowed`.
    fn select_donor_pcpu(
        &mut self,
        vms: &[VmHandle],
        vm_count: usize,
        recipient: VmDemandEval,
        below_floor_allowed: bool,
        now_tsc: u64,
    ) -> Option<DonorPick> {
        let spare_tenure = Self::us_to_cycles(SPARE_CORE_TENURE_US, self.host_tsc_khz);
        let share_hold = Self::us_to_cycles(SHARE_ROTATION_US, self.host_tsc_khz);
        // The pick, and what ranks it: not in a critical section, over desired, urgency.
        let mut best: Option<(DonorPick, bool, bool, u64)> = None;

        let mut pcpu = 0usize;
        while pcpu < MAX_PCPUS {
            if !self.managed_pcpus[pcpu] {
                pcpu += 1;
                continue;
            }
            if let CoreState::Assigned {
                vm_id: donor_vm_id,
                vcpu: donor_vcpu,
            } = self.core_states[pcpu]
                && donor_vm_id != recipient.vm_id
                && self.sibling_fit(pcpu, recipient.vm_id).is_some()
                && let Some(donor_eval_idx) = self.find_eval_idx(vm_count, donor_vm_id)
            {
                let donor_eval = self.eval_buf[donor_eval_idx];
                let over_desired = donor_eval.assigned_cores > donor_eval.desired_cores;
                let over_fair_share =
                    donor_eval.assigned_cores > recipient.committed_cores().saturating_add(1);
                // Urgency alone may move a core only while the donor keeps at least as many
                // cores per unit of weight as the recipient will have. Without that bound, the
                // more urgent VM takes the donor below its fair share, `over_fair_share` takes
                // the core back, and the two trade it on every sweep (spec 05 K7).
                let donor_weight = u64::from(vms[donor_eval.vm_idx].priority_weight().max(1));
                let recipient_weight = u64::from(vms[recipient.vm_idx].priority_weight().max(1));
                let within_share = u64::from(recipient.committed_cores() + 1) * donor_weight
                    <= u64::from(donor_eval.assigned_cores) * recipient_weight;
                // A core the donor took from a VM that wanted it as much stays for
                // `SHARE_ROTATION_US`. After that, it may go to any VM that wants more and would
                // still have no more than the donor's share: the split above an even one rotates.
                let donor_vm = &vms[donor_eval.vm_idx];
                let share_gain = donor_vm.share_gain_tsc();
                let donor_held = share_gain != 0 && now_tsc.saturating_sub(share_gain) < share_hold;
                if donor_held {
                    self.note_deadline(share_gain.saturating_add(share_hold), now_tsc);
                }
                let shareable = within_share && !donor_held;
                let lower_urgency = donor_eval.urgency < recipient.urgency && shareable;
                let above_min = donor_eval.assigned_cores > donor_eval.min_cores;

                // A VM that wants some cores but fewer than it holds may want them back by the
                // next report of its guest agent, and the two VMs would trade the core. So may
                // one that wants none, as soon as one of its vCPUs wakes: only a core it has held
                // for `SPARE_CORE_TENURE_US` counts as spare.
                let eligible = if recipient.spare_only {
                    let tenure_at = self.assigned_tsc[pcpu].saturating_add(spare_tenure);
                    if above_min && donor_eval.desired_cores == 0 {
                        self.note_deadline(tenure_at, now_tsc);
                    }
                    above_min && donor_eval.desired_cores == 0 && now_tsc >= tenure_at
                } else {
                    (above_min && (over_desired || over_fair_share || shareable))
                        || (recipient.zero_core_wakeup && below_floor_allowed && lower_urgency)
                };
                let share_move = !over_desired && !over_fair_share;
                // A `PARKED` vCPU on an assigned core either hasn't woken since the assignment
                // or has given the core back, which phase 0 reclaims. Revoking it would race
                // its wakeup.
                let donor_running = donor_vm.host_page().vcpus[donor_vcpu as usize]
                    .state
                    .load(Ordering::Acquire)
                    != VCPU_STATE_PARKED;

                if eligible && donor_running {
                    let in_cs = donor_vm.shared_page().vcpus[donor_vcpu as usize]
                        .in_critical_section
                        .load(Ordering::Acquire)
                        != 0;
                    let not_in_cs = !in_cs;

                    let replace = match best {
                        None => true,
                        Some((_, best_not_in_cs, best_over_desired, best_urgency)) => {
                            if not_in_cs != best_not_in_cs {
                                not_in_cs
                            } else if over_desired != best_over_desired {
                                over_desired
                            } else {
                                donor_eval.urgency < best_urgency
                            }
                        }
                    };

                    if replace {
                        let pick = DonorPick {
                            pcpu,
                            eval_idx: donor_eval_idx,
                            vcpu: donor_vcpu,
                            at_floor: !above_min,
                            share_move,
                        };
                        best = Some((pick, not_in_cs, over_desired, donor_eval.urgency));
                    }
                }
            }
            pcpu += 1;
        }

        best.map(|(pick, ..)| pick)
    }

    /// The VM `vm_id`, if `registration` is still its current one.
    fn find_registration(vms: &[VmHandle], vm_id: u64, registration: u64) -> Option<&VmHandle> {
        vms.iter()
            .find(|vm| vm.vm_id() == vm_id && vm.registration() == registration)
    }

    /// Makes `vcpu` of `vm_id`, if registered, free for a core again if its page says it has
    /// `pcpu`. A VM that registers again with the same page can have that from before.
    fn release_vcpu(vms: &[VmHandle], vm_id: u64, vcpu: u8, pcpu: usize) {
        if let Some(vm) = vms.iter().find(|vm| vm.vm_id() == vm_id)
            && let Some(slot) = vm.host_page().vcpus.get(vcpu as usize)
            && slot.assigned_pcpu.load(Ordering::Acquire) as usize == pcpu
        {
            vm.set_assigned_pcpu(vcpu as usize, PCPU_UNASSIGNED);
        }
    }

    #[inline]
    fn find_vm(vms: &[VmHandle], vm_count: usize, vm_id: u64) -> Option<&VmHandle> {
        let mut i = 0usize;
        while i < vm_count {
            if vms[i].vm_id() == vm_id {
                return Some(&vms[i]);
            }
            i += 1;
        }
        None
    }

    #[inline]
    fn find_eval_idx(&self, vm_count: usize, vm_id: u64) -> Option<usize> {
        let mut i = 0usize;
        while i < vm_count {
            if self.eval_buf[i].vm_id == vm_id {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use arc_swap::ArcSwap;

    use super::*;

    fn engine_with_cores(pcpus: &[usize]) -> MatrixEngine {
        MatrixEngine::new(
            Arc::new(ArcSwap::from_pointee(Vec::new())),
            Arc::new(PcpuOwnerTable::new_in_memory()),
            pcpus,
        )
    }

    fn assigned(vm_id: u64) -> CoreState {
        CoreState::Assigned { vm_id, vcpu: 0 }
    }

    /// The adaptive engine sweeps instead of sleeping until the linger ends, and keeps sweeping
    /// when it would have anyway.
    #[test]
    fn linger_sweeps_until_it_ends() {
        let sleep = Wait::Sleep {
            until_tsc: 9_000,
            reason: WakeReason::Fallback,
        };
        assert_eq!(sleep.linger(1_000, 5_000), Wait::Sweep);
        assert_eq!(sleep.linger(5_000, 5_000), sleep);
        assert_eq!(sleep.linger(1_000, 0), sleep);
        assert_eq!(Wait::Sweep.linger(6_000, 5_000), Wait::Sweep);
    }

    /// The adaptive engine sleeps until the next deadline or the fallback, whichever is first,
    /// and sweeps instead while a handoff is in flight or the wake-up is within `spin`.
    #[test]
    fn plan_wait_sleeps_until_the_earlier_of_deadline_and_fallback() {
        let mut engine = engine_with_cores(&[2]);
        let (fallback, spin) = (150_000, 60_000);
        assert_eq!(
            engine.plan_wait(1_000, 4_000, fallback, spin),
            Wait::Sleep {
                until_tsc: 151_000,
                reason: WakeReason::Fallback
            }
        );
        engine.next_deadline_tsc = 100_000;
        assert_eq!(
            engine.plan_wait(1_000, 4_000, fallback, spin),
            Wait::Sleep {
                until_tsc: 100_000,
                reason: WakeReason::Deadline
            }
        );
        // Within `spin` of the end of the sweep: not worth a sleep.
        engine.next_deadline_tsc = 64_000;
        assert_eq!(engine.plan_wait(1_000, 4_000, fallback, spin), Wait::Sweep);
        // A handoff in flight: sweep, whatever the deadline.
        engine.next_deadline_tsc = u64::MAX;
        engine.set_core_state(
            2,
            CoreState::Revoking {
                donor_vm_id: 1,
                donor_vcpu: 0,
                recipient_vm_id: 2,
                recipient_vcpu: 0,
                deadline_tsc: 30_000,
            },
        );
        assert_eq!(engine.plan_wait(1_000, 4_000, fallback, spin), Wait::Sweep);
    }

    #[test]
    fn resignal_interval_doubles_up_to_its_cap() {
        // At 3 GHz: 10 us is 30,000 cycles, 1 ms 3,000,000.
        const KHZ: u64 = 3_000_000;
        let due = |first, last, now| MatrixEngine::resignal_due(first, last, now, KHZ);
        let mut last = 1_000;
        let mut sent = vec![last];
        for now in (1_000..20_000_000).step_by(1_000) {
            if due(1_000, last, now) {
                last = now;
                sent.push(now);
            }
        }
        let intervals: Vec<u64> = sent.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(
            intervals[..8],
            [
                30_000, 30_000, 60_000, 120_000, 240_000, 480_000, 960_000, 1_920_000
            ]
        );
        assert!(intervals[8..].iter().all(|&i| i == 3_000_000));
    }

    #[test]
    fn wake_resignal_starts_at_its_own_floor() {
        // At 3 GHz: 100 us is 300,000 cycles, 1 ms 3,000,000.
        const KHZ: u64 = 3_000_000;
        let due = |first, last, now| {
            MatrixEngine::resignal_due_from(WAKE_RESIGNAL_US, first, last, now, KHZ)
        };
        let mut last = 1_000;
        let mut sent = vec![last];
        for now in (1_000..20_000_000).step_by(1_000) {
            if due(1_000, last, now) {
                last = now;
                sent.push(now);
            }
        }
        let intervals: Vec<u64> = sent.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(
            intervals[..5],
            [300_000, 300_000, 600_000, 1_200_000, 2_400_000]
        );
        assert!(intervals[5..].iter().all(|&i| i == 3_000_000));
    }

    #[test]
    fn idle_cores_skip_siblings_of_other_vms() {
        let mut engine = engine_with_cores(&[0, 1, 2, 3]);
        // Two cores: CPUs 0 and 2, and CPUs 1 and 3.
        let mut ring: [u32; MAX_PCPUS] = from_fn(|pcpu| pcpu as u32);
        ring[..4].copy_from_slice(&[2, 3, 0, 1]);
        engine.set_smt_ring(&ring);

        engine.set_core_state(0, assigned(1));
        // VM 1 gets the other thread of its core; VM 2 gets a core of its own.
        assert_eq!(engine.find_idle_pcpu(1), Some(2));
        assert_eq!(engine.find_idle_pcpu(2), Some(1));

        engine.set_core_state(1, assigned(2));
        // CPU 2 sits next to VM 1 and CPU 3 next to VM 2.
        assert_eq!(engine.find_idle_pcpu(3), None);
        assert_eq!(engine.find_idle_pcpu(2), Some(3));

        // A core being handed between VMs counts as both.
        engine.set_core_state(
            1,
            CoreState::Revoking {
                donor_vm_id: 2,
                donor_vcpu: 0,
                recipient_vm_id: 3,
                recipient_vcpu: 0,
                deadline_tsc: 0,
            },
        );
        assert_eq!(engine.find_idle_pcpu(2), None);
        assert_eq!(engine.find_idle_pcpu(3), None);
        assert_eq!(engine.find_idle_pcpu(1), Some(2));
    }

    #[test]
    fn without_a_ring_every_core_stands_alone() {
        let mut engine = engine_with_cores(&[0, 1]);
        engine.set_core_state(0, assigned(1));
        assert_eq!(engine.find_idle_pcpu(2), Some(1));
    }
}
