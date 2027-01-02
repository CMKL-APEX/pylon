// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null_mut};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering, fence};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{fmt, io, mem, ptr, result};

#[cfg(target_arch = "x86_64")]
use hypervisor::arch::x86::{MsrEntry, msr_index};
use hypervisor::{HypervisorType, MemoryVisibility, Vcpu, Vm};
use log::{info, warn};
use option_parser::{OptionParser, OptionParserError};
use pci::{PciBarRegion, UNASSIGNED_BAR_ADDRESS};
use pylon_abi::clock::read_counter;
use pylon_abi::{
    MAX_VCPUS, PCPU_UNASSIGNED, PYLON_DEFAULT_GPA, PYLON_HOST_PAGE_OFFSET,
    PYLON_KICK_PAGE_BAR_SIZE, PYLON_SHARED_PAGE_SIZE, PYLON_SHM_FILE_SIZE, PylonHeader,
    PylonHostHeader, PylonHostPage, PylonHostVcpuSlot, PylonSharedPage, PylonTelemetry,
    PylonVcpuSlot, VCPU_STATE_PARKED, VCPU_STATE_PARKING, VCPU_STATE_RUNNING,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use vm_allocator::{GuestRegionError, MemorySlotAllocator};
use vm_memory::bitmap::AtomicBitmap;
use vm_memory::guest_memory::FileOffset;
use vm_memory::mmap::MmapRegionError;
use vm_memory::{GuestAddress, MmapRegion};
use vmm_sys_util::eventfd::EventFd;
use vmm_sys_util::signal::SIGRTMIN;
use vmm_sys_util::sock_ctrl_msg::ScmSocket;

use crate::{GuestRegion, pylon_session};

// The shared page's address is declared in the architecture's layout and in the ABI crate, which
// can't see each other, so check here that they agree.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const _: () = {
    assert!(arch::layout::PYLON_SHARED_START.0 == PYLON_DEFAULT_GPA);
    assert!(arch::layout::PYLON_SHARED_SIZE == PYLON_SHARED_PAGE_SIZE as u64);
};

/// TSC rate written into `PylonHeader`: unknown. The VMM writes the header before any vCPU
/// exists, so it can't ask KVM; `pylond` measures the host TSC rate itself instead.
pub const UNKNOWN_TSC_KHZ: u64 = 0;

/// Default VM priority weight for Pylon core arbitration.
pub const DEFAULT_PRIORITY_WEIGHT: u32 = 100;

/// Halt polling limit, in nanoseconds, for a VM that parks vCPUs inside KVM. Halt polling is
/// off, so a parked vCPU costs no host CPU; polling for 50 µs made no measurable difference to
/// wake latency (`spec/08-park-in-kvm.md` §3.5, §7.4).
const PARK_IN_KVM_HALT_POLL_NS: u32 = 0;

/// Longest a vCPU stays parked inside KVM with nothing waking it, before the VMM lets it run
/// again without a core (`spec/08-park-in-kvm.md` §3.6). A parked vCPU of a busy guest wakes
/// on its own tick, every 1 to 4 ms, so this only matters for one parked with no timer armed.
const PARK_IN_KVM_BOUND: Duration = Duration::from_millis(4);

static GLOBAL_PYLON_STATE: Mutex<Option<Arc<PylonVmmState>>> = Mutex::new(None);

/// Errors associated with the Pylon VMM subsystem.
#[derive(Debug, Error)]
pub enum Error {
    /// A snapshot's saved guest page isn't one.
    #[error("Saved Pylon page has {0} bytes, expected {PYLON_SHARED_PAGE_SIZE}")]
    SavedPageSize(usize),

    /// Failed to parse `--pylon` options.
    #[error("Error parsing --pylon options")]
    OptionParse(#[source] OptionParserError),

    /// `park=kvm` on a hypervisor other than KVM.
    #[error("--pylon park=kvm needs KVM; use park=vmm")]
    ParkInKvmNeedsKvm,

    /// `shm` in `--pylon`, which was removed.
    #[error(
        "Error parsing --pylon: shm was removed; the VMM keeps the shared page in a memfd, so drop shm=<path>"
    )]
    ShmOptionRemoved,

    /// `--pylon` on a hypervisor backend that can't read the guest's counter and timer.
    #[error("--pylon is not supported on MSHV on aarch64")]
    UnsupportedHypervisor,

    /// `gpa` in `--pylon`, which was removed.
    #[error(
        "Error parsing --pylon: gpa was removed; the shared page is in a BAR of pylon-kick, so drop gpa=<address>"
    )]
    GpaOptionRemoved,

    /// Invalid vCPU count for the Pylon shared page.
    #[error("Invalid Pylon vCPU count {0} (must be between 1 and {MAX_VCPUS})")]
    InvalidVcpuCount(u32),

    /// Invalid vCPU index accessed.
    #[error("Invalid Pylon vCPU index {0}")]
    InvalidVcpuId(u32),

    /// Failed to create the shared memory `memfd`, or to duplicate its file descriptor.
    #[error("Failed to create Pylon shared memory file")]
    ShmOpen(#[source] io::Error),

    /// Failed to set the length of the shared memory file.
    #[error("Failed to resize Pylon shared memory file")]
    ShmSetLen(#[source] io::Error),

    /// Failed to seal the shared memory file's size.
    #[error("Failed to seal Pylon shared memory file")]
    ShmSeal(#[source] io::Error),

    /// Failed to `mmap` the Pylon shared memory page into VMM address space.
    #[error("Failed to mmap Pylon shared memory page")]
    ShmMmap(#[source] io::Error),

    /// Failed to create a per-vCPU `EventFd`.
    #[error("Failed to create Pylon EventFd")]
    EventFdCreate(#[source] io::Error),

    /// Failed to write to a per-vCPU `EventFd`.
    #[error("Failed to signal Pylon EventFd")]
    EventFdWrite(#[source] io::Error),

    /// Failed to build the `MmapRegion` for GPA mapping.
    #[error("Failed to build Pylon MmapRegion")]
    MmapRegionBuild(#[source] MmapRegionError),

    /// Failed to construct the `GuestRegion` at the requested GPA.
    #[error("Failed to create Pylon GuestRegion at GPA {0:#x}")]
    GuestRegionNew(u64, #[source] GuestRegionError),

    /// Failed to register the Pylon shared memory region with the hypervisor.
    #[error("Failed to register Pylon user memory region with hypervisor")]
    CreateUserMemoryRegion(#[source] GuestRegionError),

    /// Failed to connect to the `pylond` Unix domain socket.
    #[error("Failed to connect to pylond")]
    DaemonConnect(#[source] io::Error),

    /// Failed to register the VM with the `pylond` Unix domain socket.
    #[error("Failed to register VM with pylond daemon")]
    DaemonRegister(#[source] io::Error),

    /// `pylond` refused the VM's registration.
    #[error("pylond rejected the registration: {0}")]
    DaemonRejected(String),

    /// The session thread didn't report a registration in time.
    #[error("pylond didn't answer the registration within {0:?}")]
    DaemonNoAnswer(Duration),

    /// A restored vCPU's TSC runs at another rate than this host's, which `pylond` can't
    /// convert the guest's timer deadlines across (`spec/13-live-migration.md` §3.5).
    #[error(
        "The VM's TSC runs at {saved_khz} kHz and this host's at {host_khz} kHz; Pylon VMs need hosts with the same TSC rate"
    )]
    CounterRate { saved_khz: u32, host_khz: u32 },
}

/// How long a live migration's destination waits for its first registration
/// (`spec/13-live-migration.md` §3.2): the session thread's retries of a taken `vm_id` and of
/// registrations without a reply fit in it.
const REGISTER_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a live migration's source waits for its session thread to leave `pylond`.
const LEAVE_TIMEOUT: Duration = Duration::from_secs(1);

/// The difference in TSC rate, in parts per million, beyond which KVM scales a restored
/// vCPU's TSC (its `tsc_tolerance_ppm`), and Pylon refuses the restore.
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
const TSC_RATE_TOLERANCE_PPM: u64 = 250;

/// How long the VMM waits for `pylond`'s reply to its registration.
const DAEMON_REPLY_TIMEOUT: Duration = Duration::from_secs(1);

/// Replaces a registered VM's kick `irqfd`s, with one per vCPU attached
/// (`replace_kick_irqfds`).
#[derive(Serialize)]
struct DaemonKicksPayload {
    /// `KICKS_ACTION`.
    action: &'static str,
    vm_id: u64,
}

/// `pylond`'s answer to a `DaemonKicksPayload`.
#[derive(Deserialize)]
struct DaemonKicksReply {
    accepted: bool,
    message: String,
}

/// The `action` of a `DaemonKicksPayload`.
const KICKS_ACTION: &str = "kicks";

/// `pylond`'s reply to a registration (`VmRegistrationResponse` in `pylond`), ended by a
/// newline (or, from `pylond` 0.0.8, by closing the connection).
#[derive(Debug, Deserialize)]
struct DaemonRegistrationReply {
    accepted: bool,
    message: String,
    /// Set when `pylond` keeps the connection open as the VM's session.
    #[serde(default)]
    session: bool,
}

/// Where a vCPU without a core waits (`--pylon park=`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PylonPark {
    /// Halted inside KVM, so that interrupts wake it, gated by `scx_pylon`
    /// (`spec/08-park-in-kvm.md`).
    Kvm,
    /// Blocked in the VMM until `pylond` assigns a core (`spec/06-guest-kick-path.md`).
    Vmm,
}

impl PylonPark {
    /// The default for a VM on `hypervisor_type`: `Kvm` on KVM on x86_64 and aarch64, `Vmm`
    /// elsewhere. On aarch64 it was verified with real guests on the reference host
    /// (`spec/07-aarch64-support.md` A-T8). Chosen at VM creation, from the backend in use,
    /// without a system call: a `pylon` object can be read on the API thread, whose seccomp
    /// filter allows few.
    pub fn for_hypervisor(hypervisor_type: HypervisorType) -> Self {
        #[cfg(all(feature = "kvm", any(target_arch = "x86_64", target_arch = "aarch64")))]
        if hypervisor_type == HypervisorType::Kvm {
            return PylonPark::Kvm;
        }
        let _ = hypervisor_type;
        PylonPark::Vmm
    }
}

impl FromStr for PylonPark {
    type Err = String;

    fn from_str(s: &str) -> result::Result<Self, Self::Err> {
        match s {
            "kvm" => Ok(PylonPark::Kvm),
            "vmm" => Ok(PylonPark::Vmm),
            _ => Err(format!("invalid park mode {s:?} (expected kvm or vmm)")),
        }
    }
}

impl fmt::Display for PylonPark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PylonPark::Kvm => "kvm",
            PylonPark::Vmm => "vmm",
        })
    }
}

/// Configuration for the Pylon microsecond core arbitration subsystem (`--pylon`). Fields
/// missing from a serialized one, such as a `pylon` object in `vm.create`, take the command
/// line's defaults.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PylonConfig {
    /// Optional path to the `pylond` control plane Unix socket (e.g., `/run/pylon/pylond.sock`).
    pub socket: Option<PathBuf>,
    /// Where the shared page is, for a running VM that came from a VMM up to v0.0.13, which
    /// mapped it at a fixed address. `None` once the VM has booted here: the page is then in
    /// `pylon-kick`'s BAR (`spec/06-guest-kick-path.md` §4.2). Serialized even when `None`:
    /// v0.0.13 refuses a `null`, but would map the page at its default if the field were
    /// missing, away from where the guest uses it.
    pub gpa: Option<u64>,
    /// Number of vCPUs initially active at VM boot (defaults to `boot_vcpus`).
    pub initial_active_vcpus: Option<u32>,
    /// Minimum guaranteed physical cores for this VM.
    pub min_cores: u32,
    /// Maximum physical cores this VM can scale to (defaults to `max_vcpus`).
    pub max_cores: Option<u32>,
    /// Relative scheduling weight for `pylond` arbitration.
    pub priority_weight: u32,
    /// Identifier for this VM in `PylonHeader` and `pylond`.
    pub vm_id: u64,
    /// Where a vCPU without a core waits. `None` takes the default for the VM's hypervisor
    /// (`PylonPark::for_hypervisor`), chosen when the VM is created.
    pub park: Option<PylonPark>,
}

impl Default for PylonConfig {
    /// The values `--pylon` takes when it doesn't set them.
    fn default() -> Self {
        PylonConfig {
            socket: None,
            gpa: None,
            initial_active_vcpus: None,
            min_cores: 1,
            max_cores: None,
            priority_weight: DEFAULT_PRIORITY_WEIGHT,
            vm_id: 1,
            park: None,
        }
    }
}

impl PylonConfig {
    pub const SYNTAX: &'static str = "Pylon elastic core arbitration parameters \
        \"[socket=<pylond_sock_path>,\
        initial_active_vcpus=<n>,min_cores=<n>,max_cores=<n>,priority_weight=<n>,vm_id=<id>,\
        park=kvm|vmm]\"";

    /// Parses a `--pylon` CLI configuration string.
    pub fn parse(pylon: &str) -> result::Result<Self, Error> {
        let mut parser = OptionParser::new();
        parser
            .add("shm")
            .add("socket")
            .add("gpa")
            .add("initial_active_vcpus")
            .add("min_cores")
            .add("max_cores")
            .add("priority_weight")
            .add("vm_id")
            .add("park");
        parser.parse(pylon).map_err(Error::OptionParse)?;

        // Taken only to say why it is refused: a file at a path could be opened, replaced or
        // truncated by other local users.
        if parser.is_set("shm") {
            return Err(Error::ShmOptionRemoved);
        }
        if parser.is_set("gpa") {
            return Err(Error::GpaOptionRemoved);
        }

        let socket = parser
            .get("socket")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);

        let initial_active_vcpus = parser
            .convert::<u32>("initial_active_vcpus")
            .map_err(Error::OptionParse)?;
        let min_cores = parser
            .convert::<u32>("min_cores")
            .map_err(Error::OptionParse)?
            .unwrap_or(1);
        let max_cores = parser
            .convert::<u32>("max_cores")
            .map_err(Error::OptionParse)?;
        let priority_weight = parser
            .convert::<u32>("priority_weight")
            .map_err(Error::OptionParse)?
            .unwrap_or(DEFAULT_PRIORITY_WEIGHT);
        let vm_id = parser
            .convert::<u64>("vm_id")
            .map_err(Error::OptionParse)?
            .unwrap_or(1);
        let park = parser
            .convert::<PylonPark>("park")
            .map_err(Error::OptionParse)?;

        Ok(PylonConfig {
            socket,
            gpa: None,
            initial_active_vcpus,
            min_cores,
            max_cores,
            priority_weight,
            vm_id,
            park,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct DaemonRegistrationPayload {
    vm_id: u64,
    num_vcpus: u32,
    min_cores: u32,
    max_cores: u32,
    priority_weight: u32,
    /// The signal that interrupts a vCPU's `KVM_RUN` here (`KICK_SIGNAL`, as installed in
    /// `vmm/src/cpu.rs`). `pylond` sends it to a donor vCPU whose revocation deadline has
    /// passed, so the post-exit hook force-parks it (`spec/06-guest-kick-path.md` §4.4).
    kick_signal: i32,
    /// Set when vCPUs park inside KVM: the wake `EventFd` can't reach a thread blocked in
    /// `KVM_RUN`, so `pylond` also sends `kick_signal` when it assigns a core
    /// (`spec/08-park-in-kvm.md` §3.3).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    wake_by_signal: bool,
    /// Asks `pylond` to keep the connection open while the VM is registered
    /// (`spec/10-pylond-restart.md` §3.1).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    session: bool,
}

/// VMM-side Pylon runtime state managing the shared memory file (the 8,192-byte `PylonSharedPage`
/// the guest sees, then the `PylonHostPage` it doesn't) and per-vCPU park/wake primitives.
pub struct PylonVmmState {
    /// The VM's configuration, without `gpa`, which is in `fixed_gpa`.
    config: PylonConfig,
    /// `PylonConfig::gpa`. A reboot clears it and keeps the rest of the state.
    fixed_gpa: Mutex<Option<u64>>,
    boot_vcpus: u32,
    max_vcpus: u32,
    initial_active_vcpus: u32,
    shm_file: File,
    /// The whole shared memory file, `PYLON_SHM_FILE_SIZE` bytes, starting with the shared page.
    shared_page: NonNull<PylonSharedPage>,
    /// One per vCPU, written by `pylond` to deliver a revocation: `EventFd`s that nothing
    /// reads until the `pylon-kick` device exists, then the device's MSI-X `irqfd`s
    /// (`replace_kick_irqfds`). Each registration sends the current ones. Holding the lock
    /// across a registration or a replacement keeps the two from interleaving.
    kick_eventfds: Mutex<Vec<EventFd>>,
    /// One per vCPU, written by `pylond` when it assigns a core. Non-blocking when vCPUs park
    /// inside KVM: the vCPU thread then only checks it after an exit.
    wake_eventfds: Vec<EventFd>,
    /// One per vCPU: whether it is parked inside KVM (`spec/08-park-in-kvm.md` §3.1). Only the
    /// vCPU's own thread uses it.
    parked_in_kvm: Vec<AtomicBool>,
    /// One per vCPU: the bound on how long it stays parked inside KVM (§3.6).
    park_bounds: Vec<ParkBound>,
    /// One per vCPU: whether a park in the VMM was ended early for the run loop and goes on
    /// before the vCPU runs (`continue_park_in_vmm`). Only the vCPU's own thread uses it.
    parked_in_vmm: Vec<AtomicBool>,
    shutting_down: AtomicBool,
    /// Set while no `pylond` manages the VM: before it registers, and after its session ends
    /// (`spec/10-pylond-restart.md` §3.2). The VMM then parks no vCPU.
    unmanaged: AtomicBool,
    /// Wakes the session thread when the state is dropped.
    session_stop: Arc<EventFd>,
    /// `pylond`'s engine doorbell, from its registration reply: written after a vCPU state is
    /// published while the engine may be asleep (`spec/11-adaptive-engine.md` §3.5). `None`
    /// while unmanaged, or with a `pylond` that sent none.
    engine_doorbell: Mutex<Option<File>>,
    /// Set once `register` has run, so that a VM rebooted in the same process registers once.
    registered: AtomicBool,
    /// Set for a live migration's destination, which registers once its state is restored
    /// rather than when its memory is set up (`spec/13-live-migration.md` §3.1).
    registration_deferred: AtomicBool,
    /// Asks the session thread to leave `pylond` and to join it again
    /// (`spec/13-live-migration.md` §3.3).
    session_control: Arc<pylon_session::SessionControl>,
}

/// Ends a park inside KVM that nothing else ends (`spec/08-park-in-kvm.md` §3.6).
#[derive(Default)]
struct ParkBound {
    /// Interrupts the vCPU's `KVM_RUN`, created on its thread when it starts. A reboot starts
    /// a new thread, which needs its own.
    timer: Mutex<Option<ThreadTimer>>,
    /// When the vCPU runs again, if `pylond` hasn't given it a core by then. Only the
    /// vCPU's own thread uses it.
    deadline: Mutex<Option<Instant>>,
}

/// The signal `pylond` sends a vCPU thread to interrupt its `KVM_RUN` (`kick_signal`).
/// `vmm/src/cpu.rs` installs a no-op handler for it. It is a standard signal, unlike the
/// `SIGRTMIN` that pauses vCPUs: one that is pending isn't queued again, so the signals
/// `pylond` sends while a vCPU waits to run cost one handler, not one each.
pub const KICK_SIGNAL: i32 = libc::SIGUSR2;

/// A POSIX timer that sends `SIGRTMIN`, the signal that interrupts `KVM_RUN` (installed in
/// `vmm/src/cpu.rs`), to the thread that created it.
struct ThreadTimer(libc::timer_t);

// SAFETY: a `timer_t` is an id the kernel and libc look up; `timer_settime` and
// `timer_delete` may be called from any thread of the process.
unsafe impl Send for ThreadTimer {}
// SAFETY: as for `Send`; `timer_settime` is thread-safe.
unsafe impl Sync for ThreadTimer {}

impl ThreadTimer {
    fn new() -> io::Result<Self> {
        // SAFETY: `sigevent` is plain data, and all zeros is a valid value.
        let mut event: libc::sigevent = unsafe { mem::zeroed() };
        event.sigev_notify = libc::SIGEV_THREAD_ID;
        event.sigev_signo = SIGRTMIN();
        // SAFETY: `gettid` has no preconditions.
        event.sigev_notify_thread_id = unsafe { libc::gettid() };
        let mut timer: libc::timer_t = null_mut();
        // SAFETY: `event` and `timer` are valid for the call, and `event` names a thread of
        // this process.
        let ret = unsafe { libc::timer_create(libc::CLOCK_MONOTONIC, &mut event, &mut timer) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(timer))
    }

    /// Fires after `period`, then again every `period`, until set again. A zero `period`
    /// stops it. Firing again covers a signal that lands just before `KVM_RUN` sleeps: the
    /// handler does nothing, so that one is lost.
    fn set(&self, period: Duration) {
        let period = libc::timespec {
            tv_sec: period.as_secs() as _,
            tv_nsec: period.subsec_nanos() as _,
        };
        let value = libc::itimerspec {
            it_interval: period,
            it_value: period,
        };
        // SAFETY: `self.0` is a timer created by `timer_create` and not yet deleted, and
        // `value` is valid for the call.
        if unsafe { libc::timer_settime(self.0, 0, &value, null_mut()) } != 0 {
            warn!(
                "Pylon: failed to set the park bound timer: {}",
                io::Error::last_os_error()
            );
        }
    }
}

#[cfg(test)]
impl ParkBound {
    fn is_armed(&self) -> bool {
        let timer = self.timer.lock().unwrap();
        timer.as_ref().is_some_and(ThreadTimer::is_armed)
    }
}

#[cfg(test)]
impl ThreadTimer {
    fn is_armed(&self) -> bool {
        // SAFETY: all zeros is a valid `itimerspec`.
        let mut value: libc::itimerspec = unsafe { mem::zeroed() };
        // SAFETY: `self.0` is a live timer, and `value` is valid for the call.
        assert_eq!(unsafe { libc::timer_gettime(self.0, &mut value) }, 0);
        value.it_value.tv_sec != 0 || value.it_value.tv_nsec != 0
    }
}

impl Drop for ThreadTimer {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a timer created by `timer_create`, deleted only here.
        unsafe { libc::timer_delete(self.0) };
    }
}

// SAFETY: `PylonVmmState` owns an `mmap`-backed `PylonSharedPage` whose fields after initialization
// are accessed exclusively via atomic operations (`AtomicU8`, `AtomicU32`, `AtomicU64`).
unsafe impl Send for PylonVmmState {}
// SAFETY: Concurrent access to `PylonSharedPage` across vCPU threads and VMM control threads uses
// cache-line-aligned atomic fields and thread-safe `EventFd` descriptors.
unsafe impl Sync for PylonVmmState {}

impl Drop for PylonVmmState {
    fn drop(&mut self) {
        let _ = self.session_stop.write(1);
        // SAFETY: `self.shared_page` was created via `libc::mmap` with length `PYLON_SHM_FILE_SIZE`
        // in `PylonVmmState::new` and remains valid until `Drop`.
        unsafe {
            libc::munmap(self.shared_page.as_ptr().cast(), PYLON_SHM_FILE_SIZE);
        }
    }
}

impl PylonVmmState {
    /// Creates and initializes the Pylon shared memory page and per-vCPU eventfds.
    pub fn new(
        config: &PylonConfig,
        boot_vcpus: u32,
        max_vcpus: u32,
    ) -> result::Result<Arc<Self>, Error> {
        let num_vcpus = max_vcpus.max(boot_vcpus);
        if num_vcpus == 0 || (num_vcpus as usize) > MAX_VCPUS {
            return Err(Error::InvalidVcpuCount(num_vcpus));
        }

        let shm_file = create_shm_memfd(config.vm_id)?;

        // SAFETY: Mapping a valid file descriptor of `PYLON_SHM_FILE_SIZE` bytes with `MAP_SHARED`
        // into process memory.
        let mapped_ptr = unsafe {
            libc::mmap(
                null_mut(),
                PYLON_SHM_FILE_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                shm_file.as_raw_fd(),
                0,
            )
        };
        if mapped_ptr == libc::MAP_FAILED {
            return Err(Error::ShmMmap(io::Error::last_os_error()));
        }

        let shared_page = NonNull::new(mapped_ptr.cast::<PylonSharedPage>())
            .ok_or_else(|| Error::ShmMmap(io::Error::other("mmap returned null pointer")))?;

        // Zero-initialize the whole file and write the headers.
        // SAFETY: `shared_page` points to a valid writable `MAP_SHARED` region of
        // `PYLON_SHM_FILE_SIZE` bytes, and the host page lies inside it, page-aligned.
        unsafe {
            ptr::write_bytes(shared_page.as_ptr().cast::<u8>(), 0, PYLON_SHM_FILE_SIZE);
            ptr::write(
                &raw mut (*host_page_ptr(shared_page)).header,
                PylonHostHeader::new(),
            );
            ptr::write(
                &raw mut (*shared_page.as_ptr()).header,
                PylonHeader::new(config.vm_id, num_vcpus, UNKNOWN_TSC_KHZ),
            );
        }
        // `pylond` treats a parked vCPU as free for a core only while its `assigned_pcpu` is
        // unassigned, which zeroing doesn't produce.
        // SAFETY: `shared_page` points to the mapping initialized above, and its vCPU slots are
        // only accessed through atomics.
        let (page, host_page) = unsafe { (shared_page.as_ref(), &*host_page_ptr(shared_page)) };
        for slot in &page.vcpus {
            slot.assigned_pcpu.store(PCPU_UNASSIGNED, Ordering::Release);
        }
        for slot in &host_page.vcpus {
            slot.assigned_pcpu.store(PCPU_UNASSIGNED, Ordering::Release);
        }

        let wake_flags = if config.park == Some(PylonPark::Kvm) {
            libc::EFD_NONBLOCK
        } else {
            0
        };
        let mut kick_eventfds = Vec::with_capacity(num_vcpus as usize);
        let mut wake_eventfds = Vec::with_capacity(num_vcpus as usize);
        for _ in 0..num_vcpus {
            kick_eventfds.push(EventFd::new(libc::EFD_NONBLOCK).map_err(Error::EventFdCreate)?);
            wake_eventfds.push(EventFd::new(wake_flags).map_err(Error::EventFdCreate)?);
        }

        let initial_active_vcpus = config
            .initial_active_vcpus
            .unwrap_or(boot_vcpus)
            .min(num_vcpus);

        let state = Arc::new(Self {
            config: config.clone(),
            fixed_gpa: Mutex::new(None),
            boot_vcpus,
            max_vcpus: num_vcpus,
            initial_active_vcpus,
            shm_file,
            shared_page,
            kick_eventfds: Mutex::new(kick_eventfds),
            wake_eventfds,
            parked_in_kvm: (0..num_vcpus).map(|_| AtomicBool::new(false)).collect(),
            park_bounds: (0..num_vcpus).map(|_| ParkBound::default()).collect(),
            parked_in_vmm: (0..num_vcpus).map(|_| AtomicBool::new(false)).collect(),
            shutting_down: AtomicBool::new(false),
            unmanaged: AtomicBool::new(true),
            engine_doorbell: Mutex::new(None),
            session_stop: Arc::new(EventFd::new(libc::EFD_NONBLOCK).map_err(Error::EventFdCreate)?),
            registered: AtomicBool::new(false),
            registration_deferred: AtomicBool::new(false),
            session_control: Arc::new(
                pylon_session::SessionControl::new().map_err(Error::EventFdCreate)?,
            ),
        });

        Ok(state)
    }

    /// Registers the VM with `pylond` if `socket=` is set, once per process, from the
    /// `pylon-session` thread, which also registers it again after a `pylond` restart
    /// (`spec/10-pylond-restart.md`).
    ///
    /// Not part of `new`, which runs while the command line is parsed, before the logger is
    /// installed: a failed registration has to show in the VMM's log.
    pub fn register(self: &Arc<Self>) {
        if self.registration_deferred.load(Ordering::Acquire) {
            return;
        }
        let Some(socket_path) = self.config.socket.clone() else {
            return;
        };
        if self.registered.swap(true, Ordering::AcqRel) {
            return;
        }
        if !socket_path.exists() {
            warn!(
                "Pylon: pylond socket {socket_path:?} doesn't exist; VM {} runs unmanaged \
                 until it appears",
                self.config.vm_id
            );
        }
        if let Err(e) = self.start_session(socket_path, None) {
            warn!(
                "Pylon: failed to start the pylond session thread; VM {} runs unmanaged: {e}",
                self.config.vm_id
            );
        }
    }

    fn start_session(
        self: &Arc<Self>,
        socket_path: PathBuf,
        report: Option<pylon_session::Report>,
    ) -> io::Result<()> {
        pylon_session::spawn(
            Arc::downgrade(self),
            socket_path,
            Arc::clone(&self.session_stop),
            Arc::clone(&self.session_control),
            report,
        )
    }

    /// Makes `register` do nothing, for a live migration's destination, which registers with
    /// `register_and_wait` once its state is restored (`spec/13-live-migration.md` §3.1).
    pub fn defer_registration(&self) {
        self.registration_deferred.store(true, Ordering::Release);
    }

    /// Registers the VM with `pylond` from the session thread, as `register` does, and waits
    /// for the outcome. A VM that `pylond` refuses, or that finds no `pylond`, isn't run
    /// unmanaged: the error is returned and the session thread ends
    /// (`spec/13-live-migration.md` §3.2). A VM without `socket=` has nothing to register.
    pub fn register_and_wait(self: &Arc<Self>) -> result::Result<(), Error> {
        let Some(socket_path) = self.config.socket.clone() else {
            return Ok(());
        };
        if self.registered.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let (report, outcome) = mpsc::channel();
        self.start_session(socket_path, Some(report))
            .map_err(Error::DaemonRegister)?;
        match outcome.recv_timeout(REGISTER_WAIT_TIMEOUT) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                // The session thread reported the failure and ended: there is no session for
                // the receive's error path to leave.
                self.registered.store(false, Ordering::Release);
                Err(e)
            }
            // The session thread may still be retrying: a leave stops it.
            Err(_) => Err(Error::DaemonNoAnswer(REGISTER_WAIT_TIMEOUT)),
        }
    }

    /// Ends the VM's `pylond` session and keeps it unregistered until `rejoin`, for a live
    /// migration's source just before it sends its state (`spec/13-live-migration.md` §3.3).
    /// `pylond` frees the VM's cores and its `vm_id`. Waits until the session is closed.
    pub fn leave(&self) {
        if !self.registered.load(Ordering::Acquire) {
            return;
        }
        if self.session_control.leave(LEAVE_TIMEOUT) {
            info!("Pylon: VM {} left pylond", self.config.vm_id);
        } else {
            warn!(
                "Pylon: VM {} didn't leave pylond within {LEAVE_TIMEOUT:?}",
                self.config.vm_id
            );
        }
    }

    /// Registers the VM again after `leave`, as after a `pylond` restart. Doesn't wait.
    ///
    /// `retry_taken` is for a failed migration, whose destination may hold the `vm_id` on the
    /// same `pylond` until its VMM exits: the VM then keeps trying to register. A destination
    /// that runs the VM holds the `vm_id` for good.
    pub fn rejoin(&self, retry_taken: bool) {
        self.session_control.rejoin(retry_taken);
    }

    /// Where vCPUs park, for logs.
    pub(crate) fn park_location(&self) -> &'static str {
        match self.park() {
            PylonPark::Kvm => "inside KVM",
            PylonPark::Vmm => "in the VMM",
        }
    }

    /// Replaces `pylond`'s engine doorbell.
    fn set_engine_doorbell(&self, doorbell: Option<File>) {
        if let Ok(mut current) = self.engine_doorbell.lock() {
            *current = doorbell;
        }
    }

    /// Rings `pylond`'s engine doorbell, after a vCPU state was published, if its engine may
    /// be asleep (`spec/11-adaptive-engine.md` §3.5). The fence orders the state before the
    /// read of `engine_waiting`, against `pylond`'s fence after it sets it (§3.8): either this
    /// sees it set, or the engine's next sweep sees the state.
    fn notify_engine(&self) {
        fence(Ordering::SeqCst);
        if self
            .host_page()
            .header
            .engine_waiting
            .load(Ordering::Relaxed)
            == 0
        {
            return;
        }
        if let Ok(doorbell) = self.engine_doorbell.lock()
            && let Some(doorbell) = doorbell.as_ref()
        {
            // A full counter means a ring is pending already.
            let _ = (&*doorbell).write(&1u64.to_ne_bytes());
        }
    }

    /// Whether `pylond` manages the VM (`spec/10-pylond-restart.md` §3.2).
    pub fn is_managed(&self) -> bool {
        !self.unmanaged.load(Ordering::SeqCst)
    }

    /// Lets vCPUs park again, just before the VM registers.
    pub(crate) fn set_managed(&self) {
        self.unmanaged.store(false, Ordering::SeqCst);
    }

    /// Makes the VM unmanaged: no vCPU parks, pending revocations are dropped, and every
    /// parked vCPU is woken to run under the host's scheduler (`spec/10-pylond-restart.md`
    /// §3.2). Returns whether it was managed.
    pub(crate) fn set_unmanaged(&self) -> bool {
        let was_managed = !self.unmanaged.swap(true, Ordering::SeqCst);
        self.set_engine_doorbell(None);
        for vcpu_id in 0..self.max_vcpus {
            if let (Some(slot), Some(host)) = (self.vcpu_slot(vcpu_id), self.host_slot(vcpu_id)) {
                host.revoke_requested.store(0, Ordering::Release);
                slot.revoke_requested.store(0, Ordering::Release);
            }
        }
        self.wake_parked_vcpus();
        was_managed
    }

    /// Wakes every started vCPU that is still `PARKED`, as `pylond` would give it a core:
    /// its wake `EventFd` for a park in the VMM, its thread's signal for a park inside KVM.
    /// The vCPU then sees the VM unmanaged and runs.
    pub(crate) fn wake_parked_vcpus(&self) {
        for vcpu_id in 0..self.max_vcpus {
            let Some(host) = self.host_slot(vcpu_id) else {
                continue;
            };
            let tid = host.host_tid.load(Ordering::Acquire);
            if tid == 0 || host.state.load(Ordering::Acquire) != VCPU_STATE_PARKED {
                continue;
            }
            match self.park() {
                PylonPark::Vmm => {
                    let _ = self.wake_vcpu(vcpu_id);
                }
                PylonPark::Kvm => signal_own_thread(tid),
            }
        }
    }

    /// Whether every started vCPU runs, none parked.
    pub(crate) fn all_vcpus_running(&self) -> bool {
        self.host_page()
            .vcpus
            .iter()
            .take(self.max_vcpus as usize)
            .filter(|host| host.host_tid.load(Ordering::Acquire) != 0)
            .all(|host| host.state.load(Ordering::Acquire) != VCPU_STATE_PARKED)
    }

    /// Prepares the slots of an unmanaged VM, whose vCPUs all run, for a new registration,
    /// as at boot: no core, no revocation, and the vCPUs beyond `initial_active_vcpus` tagged
    /// `park_on_boot`, which `pylond` parks first (`spec/10-pylond-restart.md` §3.4). A wake
    /// left in an `EventFd` by an earlier `pylond` would end the next park at once, so they
    /// are emptied.
    pub(crate) fn reset_for_registration(&self) {
        for vcpu_id in 0..self.max_vcpus {
            let (Some(slot), Some(host)) = (self.vcpu_slot(vcpu_id), self.host_slot(vcpu_id))
            else {
                continue;
            };
            drain_eventfd(&self.wake_eventfds[vcpu_id as usize]);
            host.assigned_pcpu.store(PCPU_UNASSIGNED, Ordering::Release);
            slot.assigned_pcpu.store(PCPU_UNASSIGNED, Ordering::Release);
            host.revoke_requested.store(0, Ordering::Release);
            slot.revoke_requested.store(0, Ordering::Release);
            if host.host_tid.load(Ordering::Acquire) == 0 {
                continue;
            }
            let park_on_boot = u8::from(vcpu_id >= self.initial_active_vcpus);
            host.park_on_boot.store(park_on_boot, Ordering::Release);
            slot.park_on_boot.store(park_on_boot, Ordering::Release);
        }
    }

    /// Connects to `pylond` over Unix domain socket and transmits VM registration metadata
    /// along with `shm_fd`, per-vCPU `kick_eventfds`, and per-vCPU `wake_eventfds` via `SCM_RIGHTS`.
    /// Returns the connection when `pylond` keeps it open as the VM's session, or `None` when
    /// it doesn't (`pylond` 0.0.8).
    pub fn register_with_daemon(
        &self,
        socket_path: &Path,
    ) -> result::Result<Option<UnixStream>, Error> {
        let stream = UnixStream::connect(socket_path).map_err(Error::DaemonConnect)?;
        let payload = DaemonRegistrationPayload {
            vm_id: self.config.vm_id,
            num_vcpus: self.max_vcpus,
            min_cores: self.config.min_cores,
            max_cores: self.config.max_cores.unwrap_or(self.max_vcpus),
            priority_weight: self.config.priority_weight,
            kick_signal: KICK_SIGNAL,
            wake_by_signal: self.park() == PylonPark::Kvm,
            session: true,
        };
        let mut json_bytes =
            serde_json::to_vec(&payload).map_err(|e| Error::DaemonRegister(io::Error::other(e)))?;
        json_bytes.push(b'\n');

        // Held until the reply: a `pylon-kick` device created meanwhile replaces the kicks
        // after this registration, not before it.
        let kicks = self.kick_eventfds.lock().unwrap();
        let mut fds = Vec::with_capacity(1 + 2 * (self.max_vcpus as usize));
        fds.push(self.shm_file.as_raw_fd());
        for kick in kicks.iter() {
            fds.push(kick.as_raw_fd());
        }
        for wake in &self.wake_eventfds {
            fds.push(wake.as_raw_fd());
        }

        stream
            .send_with_fds(&[json_bytes.as_slice()], &fds)
            .map_err(|e| Error::DaemonRegister(e.into()))?;

        stream
            .set_read_timeout(Some(DAEMON_REPLY_TIMEOUT))
            .map_err(Error::DaemonRegister)?;
        // The reply ends with a newline, or, from `pylond` 0.0.8, when it closes the
        // connection. Read a byte at a time: nothing follows it over a session.
        // From `pylond` 0.0.11, the reply's first byte carries the engine doorbell
        // (`spec/11-adaptive-engine.md` §3.5).
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        let mut doorbell = None;
        loop {
            match stream.recv_with_fd(&mut byte) {
                Ok((n, fd)) => {
                    if fd.is_some() {
                        doorbell = fd;
                    }
                    match n {
                        0 => break,
                        _ if byte[0] == b'\n' => break,
                        _ => reply.push(byte[0]),
                    }
                }
                Err(e) if e.errno() == libc::EINTR => continue,
                Err(e) => {
                    return Err(Error::DaemonRegister(io::Error::from_raw_os_error(
                        e.errno(),
                    )));
                }
            }
        }
        let reply: DaemonRegistrationReply = serde_json::from_slice(&reply)
            .map_err(|e| Error::DaemonRegister(io::Error::other(e)))?;
        if !reply.accepted {
            return Err(Error::DaemonRejected(reply.message));
        }
        self.set_engine_doorbell(doorbell);
        if !reply.session {
            return Ok(None);
        }
        stream
            .set_read_timeout(None)
            .map_err(Error::DaemonRegister)?;
        Ok(Some(stream))
    }

    /// Where the shared page is, if it isn't in `pylon-kick`'s BAR (`PylonConfig::gpa`).
    pub fn fixed_gpa(&self) -> Option<u64> {
        *self.fixed_gpa.lock().unwrap()
    }

    /// Makes a guest region of the 8,192-byte shared page, the start of the shared memory
    /// `memfd`, without mapping it in the guest yet.
    ///
    /// The page gets its own hypervisor memory slot but stays out of `GuestMemory`: anything
    /// built from guest RAM (E820, PVH memmap, ACPI, hotplug layout) would otherwise report it
    /// to the guest as RAM.
    fn page_region(
        &self,
        gpa: GuestAddress,
        vm: &Arc<dyn Vm>,
        memory_slots: &Arc<MemorySlotAllocator>,
    ) -> result::Result<GuestRegion, Error> {
        let shm_clone = self.shm_file.try_clone().map_err(Error::ShmOpen)?;
        let mapping = MmapRegion::build(
            Some(FileOffset::new(shm_clone, 0)),
            PYLON_SHARED_PAGE_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
        )
        .map_err(Error::MmapRegionBuild)?;
        guest_region(mapping, gpa, vm, memory_slots)
    }

    /// Maps the shared page into guest physical memory at `gpa`. The caller must keep the
    /// returned region alive as long as the VM.
    fn setup_gpa_mapping(
        &self,
        gpa: u64,
        vm: &Arc<dyn Vm>,
        memory_slots: &Arc<MemorySlotAllocator>,
    ) -> result::Result<Arc<GuestRegion>, Error> {
        let region = self.page_region(GuestAddress(gpa), vm, memory_slots)?;
        region.register().map_err(Error::CreateUserMemoryRegion)?;

        info!(
            "Pylon: mapped 8192B shared memory page at GPA {gpa:#x} (slot {})",
            region.slot().unwrap()
        );

        Ok(Arc::new(region))
    }

    /// The contents of `pylon-kick`'s `PYLON_KICK_PAGE_BAR`, for the device to map where the
    /// guest places the BAR: the shared page, then zeroed memory to the end of the BAR.
    ///
    /// The rest is a mapping of its own because the `memfd` goes on with `PylonHostPage`, which
    /// the guest must not see. It is backed at all because a guest access to a hole exits as
    /// MMIO, and on aarch64 KVM can't decode every instruction that could make one.
    pub fn bar_regions(
        &self,
        vm: &Arc<dyn Vm>,
        memory_slots: &Arc<MemorySlotAllocator>,
    ) -> result::Result<[PciBarRegion; 2], Error> {
        let unassigned = GuestAddress(UNASSIGNED_BAR_ADDRESS);
        let page = self.page_region(unassigned, vm, memory_slots)?;
        let rest = MmapRegion::build(
            None,
            PYLON_KICK_PAGE_BAR_SIZE as usize - PYLON_SHARED_PAGE_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
        )
        .map_err(Error::MmapRegionBuild)?;
        let rest = guest_region(rest, unassigned, vm, memory_slots)?;
        Ok([
            PciBarRegion::new(page),
            PciBarRegion::with_bar_offset(rest, PYLON_SHARED_PAGE_SIZE as u64),
        ])
    }

    /// Whether this state is the one a VM with `config` and these vCPU counts needs, as after
    /// a reboot (`configure_for_vm`).
    fn serves(&self, config: &PylonConfig, boot_vcpus: u32, max_vcpus: u32) -> bool {
        self.config == *config
            && self.boot_vcpus == boot_vcpus
            && self.max_vcpus == max_vcpus.max(boot_vcpus)
    }

    /// Where a vCPU without a core waits. `configure_for_vm` sets the VM's default in the
    /// configuration; a state made without it parks in the VMM.
    pub fn park(&self) -> PylonPark {
        self.config.park.unwrap_or(PylonPark::Vmm)
    }

    /// The guest's page (`PylonSharedPage`), as `pylon-kick` saves it in a snapshot
    /// (`spec/12-snapshot-restore.md` §3.3). The VM is paused, but `pylond` may still write its
    /// own fields, which a restore doesn't keep.
    pub fn guest_page_bytes(&self) -> Vec<u8> {
        let base = self.shared_page.as_ptr().cast::<u8>();
        (0..PYLON_SHARED_PAGE_SIZE)
            // SAFETY: the mapping holds `PYLON_SHM_FILE_SIZE` bytes from `base`, and the guest
            // page is the first `PYLON_SHARED_PAGE_SIZE` of them. The reads are volatile:
            // another process may write the page meanwhile.
            .map(|i| unsafe { ptr::read_volatile(base.add(i)) })
            .collect()
    }

    /// Writes back what the guest wrote in a page saved by `guest_page_bytes`: its telemetry,
    /// the heartbeat among it, and each vCPU's `in_critical_section`. Everything else stays as
    /// `new` made it, as for a new VM under this configuration's `vm_id`
    /// (`spec/12-snapshot-restore.md` §3.4). Called before the vCPU threads start.
    pub fn restore_guest_page(&self, saved: &[u8]) -> result::Result<(), Error> {
        if saved.len() != PYLON_SHARED_PAGE_SIZE {
            return Err(Error::SavedPageSize(saved.len()));
        }
        let base = self.shared_page.as_ptr().cast::<u8>();
        let restore = |offset: usize, len: usize| {
            for (i, byte) in saved.iter().enumerate().skip(offset).take(len) {
                // SAFETY: `i` is inside the guest page, which is inside the mapping. Volatile,
                // as `pylond` may read the page meanwhile.
                unsafe { ptr::write_volatile(base.add(i), *byte) };
            }
        };
        restore(
            mem::offset_of!(PylonSharedPage, telemetry),
            mem::size_of::<PylonTelemetry>(),
        );
        for vcpu in 0..self.max_vcpus as usize {
            restore(
                mem::offset_of!(PylonSharedPage, vcpus)
                    + vcpu * mem::size_of::<PylonVcpuSlot>()
                    + mem::offset_of!(PylonVcpuSlot, in_critical_section),
                1,
            );
        }
        Ok(())
    }

    /// Clears what the old guest left in the state, which a reboot keeps. No vCPU thread runs
    /// yet.
    ///
    /// The heartbeat must go, because it says that the guest has booted: with the old guest's,
    /// vCPUs tagged `park_on_boot` parked before the new guest had brought them online, and it
    /// booted without them. No new thread is parked either, and a wake left in an `EventFd`
    /// would end its first park at once.
    fn reset_for_reboot(&self) {
        let telemetry = &self.shared_page().telemetry;
        telemetry.runnable_threads.store(0, Ordering::Relaxed);
        telemetry.guest_heartbeat.store(0, Ordering::Release);
        for (vcpu, wake) in self.wake_eventfds.iter().enumerate() {
            self.parked_in_kvm[vcpu].store(false, Ordering::Relaxed);
            self.parked_in_vmm[vcpu].store(false, Ordering::Relaxed);
            drain_eventfd(wake);
        }
    }

    /// Whether `vcpu_id` is parked inside KVM. Read for a snapshot, once the VM is paused.
    pub fn is_parked_in_kvm(&self, vcpu_id: u32) -> bool {
        self.parked_in_kvm
            .get(vcpu_id as usize)
            .is_some_and(|parked| parked.load(Ordering::Acquire))
    }

    /// Returns a reference to the Pylon configuration.
    pub fn config(&self) -> &PylonConfig {
        &self.config
    }

    /// Returns the boot vCPU count configured for this VM.
    pub fn boot_vcpus(&self) -> u32 {
        self.boot_vcpus
    }

    /// Returns the maximum vCPU count configured for this VM.
    pub fn max_vcpus(&self) -> u32 {
        self.max_vcpus
    }

    /// Returns the number of initially active vCPUs at boot.
    pub fn initial_active_vcpus(&self) -> u32 {
        self.initial_active_vcpus
    }

    /// Returns a shared reference to the memory-mapped `PylonSharedPage`.
    pub fn shared_page(&self) -> &PylonSharedPage {
        // SAFETY: `self.shared_page` is valid for the lifetime of `self` and all mutable fields
        // within `PylonSharedPage` use interior atomic mutability.
        unsafe { self.shared_page.as_ref() }
    }

    /// Returns a reference to the `PylonVcpuSlot` for `vcpu_id`.
    pub fn vcpu_slot(&self, vcpu_id: u32) -> Option<&PylonVcpuSlot> {
        if vcpu_id < self.max_vcpus && (vcpu_id as usize) < MAX_VCPUS {
            Some(&self.shared_page().vcpus[vcpu_id as usize])
        } else {
            None
        }
    }

    /// Returns a shared reference to the `PylonHostPage`, which the guest doesn't see.
    pub fn host_page(&self) -> &PylonHostPage {
        // SAFETY: the host page lies inside the mapping, which is valid for the lifetime of
        // `self`, and all its mutable fields use interior atomic mutability.
        unsafe { &*host_page_ptr(self.shared_page) }
    }

    /// Returns a reference to the `PylonHostVcpuSlot` for `vcpu_id`.
    pub fn host_slot(&self, vcpu_id: u32) -> Option<&PylonHostVcpuSlot> {
        if vcpu_id < self.max_vcpus && (vcpu_id as usize) < MAX_VCPUS {
            Some(&self.host_page().vcpus[vcpu_id as usize])
        } else {
            None
        }
    }

    /// Returns the wake `EventFd` for `vcpu_id`.
    pub fn wake_eventfd(&self, vcpu_id: u32) -> Option<&EventFd> {
        self.wake_eventfds.get(vcpu_id as usize)
    }

    /// Makes `irqfds`, one per vCPU, the VM's kick `irqfd`s: the MSI-X `irqfd`s of its
    /// `pylon-kick` device, which a new device, at a reboot or a restore, replaces
    /// (`spec/06-guest-kick-path.md` §4.2). Keeps them for the next registration, and hands
    /// them to `pylond` now if it manages the VM. A `pylond` that refuses them, such as one
    /// from before 0.0.13, keeps writing the old ones, and no kick reaches the guest: every
    /// revocation is then forced.
    pub fn replace_kick_irqfds(&self, irqfds: Vec<EventFd>) {
        let mut kicks = self.kick_eventfds.lock().unwrap();
        *kicks = irqfds;
        let Some(socket_path) = &self.config.socket else {
            return;
        };
        if !self.is_managed() {
            return;
        }
        match self.send_kick_irqfds(socket_path, &kicks) {
            Ok(()) => info!(
                "Pylon: pylond kicks VM {} through its pylon-kick device",
                self.config.vm_id
            ),
            Err(e) => warn!(
                "Pylon: pylond didn't take VM {}'s kick irqfds, so its kicks don't reach the \
                 guest and every revocation is forced: {e}",
                self.config.vm_id
            ),
        }
    }

    /// A copy of vCPU `vcpu_id`'s current kick `EventFd`.
    #[cfg(test)]
    pub(crate) fn kick_eventfd(&self, vcpu_id: u32) -> Option<EventFd> {
        let kicks = self.kick_eventfds.lock().unwrap();
        kicks
            .get(vcpu_id as usize)
            .map(|kick| kick.try_clone().unwrap())
    }

    /// Sends `kicks` to `pylond` as the VM's kick `irqfd`s and waits for its answer.
    fn send_kick_irqfds(&self, socket_path: &Path, kicks: &[EventFd]) -> result::Result<(), Error> {
        let mut stream = UnixStream::connect(socket_path).map_err(Error::DaemonConnect)?;
        let payload = DaemonKicksPayload {
            action: KICKS_ACTION,
            vm_id: self.config.vm_id,
        };
        let mut json_bytes =
            serde_json::to_vec(&payload).map_err(|e| Error::DaemonRegister(io::Error::other(e)))?;
        json_bytes.push(b'\n');
        let fds: Vec<RawFd> = kicks.iter().map(AsRawFd::as_raw_fd).collect();
        stream
            .send_with_fds(&[json_bytes.as_slice()], &fds)
            .map_err(|e| Error::DaemonRegister(e.into()))?;
        stream
            .set_read_timeout(Some(DAEMON_REPLY_TIMEOUT))
            .map_err(Error::DaemonRegister)?;
        let mut reply = Vec::new();
        stream
            .read_to_end(&mut reply)
            .map_err(Error::DaemonRegister)?;
        let reply: DaemonKicksReply = serde_json::from_slice(reply.trim_ascii_end())
            .map_err(|e| Error::DaemonRegister(io::Error::other(e)))?;
        if !reply.accepted {
            return Err(Error::DaemonRejected(reply.message));
        }
        Ok(())
    }

    /// Stores the Linux kernel thread ID (`gettid()`) into the vCPU's host slot, then into its
    /// shared page slot for the guest.
    pub fn register_vcpu_tid(&self, vcpu_id: u32, tid: u32) {
        if let Some(host) = self.host_slot(vcpu_id) {
            host.host_tid.store(tid, Ordering::Release);
        }
        if let Some(slot) = self.vcpu_slot(vcpu_id) {
            slot.host_tid.store(tid, Ordering::Release);
        }
    }

    /// Called at the start of each vCPU thread (`vmm/src/cpu.rs`): records `gettid()` in
    /// `host_tid`, records the guest TSC offset measured with `read_guest_tsc` in
    /// `guest_tsc_offset`, and tags vCPUs with `vcpu_id >= initial_active_vcpus` as
    /// `park_on_boot`.
    ///
    /// Those vCPUs are not parked yet. A guest brings its secondary CPUs online at boot, and
    /// a vCPU whose thread never runs doesn't answer (aarch64's `PSCI CPU_ON`, x86_64's
    /// INIT/SIPI): the guest waits for each CPU, gives up, and boots without it. So they run
    /// until the guest reports it is up, and `pylond` then asks the VMM to park them
    /// (`check_and_park_vcpu`).
    pub fn on_vcpu_thread_start(&self, vcpu_id: u32, read_guest_tsc: impl FnOnce() -> Option<u64>) {
        // SAFETY: `libc::gettid()` is always safe to call in a Linux thread context.
        let tid = unsafe { libc::gettid() as u32 };
        self.register_vcpu_tid(vcpu_id, tid);

        let (Some(slot), Some(host)) = (self.vcpu_slot(vcpu_id), self.host_slot(vcpu_id)) else {
            return;
        };

        if let Some(offset) = measure_guest_tsc_offset(read_guest_tsc) {
            slot.guest_tsc_offset.store(offset, Ordering::Release);
        }

        if vcpu_id >= self.initial_active_vcpus {
            host.park_on_boot.store(1, Ordering::Release);
            slot.park_on_boot.store(1, Ordering::Release);
        }
        if self.park() == PylonPark::Kvm {
            match ThreadTimer::new() {
                Ok(timer) => {
                    let bound = &self.park_bounds[vcpu_id as usize];
                    *bound.timer.lock().unwrap() = Some(timer);
                    *bound.deadline.lock().unwrap() = None;
                }
                Err(e) => warn!("Pylon: no park bound for vCPU {vcpu_id}: {e}"),
            }
        }
        host.state.store(VCPU_STATE_RUNNING, Ordering::Release);
        slot.state.store(VCPU_STATE_RUNNING, Ordering::Release);
        self.notify_engine();
    }

    /// Counts a `KVM_RUN` entry or return of `vcpu_id`'s thread in `kvm_run_seq`, which is odd
    /// while the thread is in the guest. Only the vCPU's thread writes it.
    pub fn count_kvm_run(&self, vcpu_id: u32) {
        if let Some(host) = self.host_slot(vcpu_id) {
            let seq = host.kvm_run_seq.load(Ordering::Relaxed);
            host.kvm_run_seq
                .store(seq.wrapping_add(1), Ordering::Release);
        }
    }

    /// Post-exit park handler called inside the vCPU run loop (`vmm/src/cpu.rs`) after every
    /// exit to userspace, with the vCPU lock dropped.
    ///
    /// Parks the vCPU when the guest asked to (`state == VCPU_STATE_PARKING`), or when `pylond`
    /// requested a revocation whose `revoke_deadline_tsc` has passed
    /// (`spec/06-guest-kick-path.md` §4.4). A vCPU tagged `park_on_boot` parks as soon as
    /// `pylond` requests it, whatever the deadline: the guest has just brought it online and it
    /// holds no lock. That park isn't a yield: it updates neither `yield_count` nor
    /// `forced_preempt_count`, and clears the tag. A pending revocation still inside its grace period
    /// doesn't park the vCPU: the guest hasn't agreed and may hold a lock. On parking, clears
    /// `revoke_requested`, updates the yield counters, publishes `VCPU_STATE_PARKED`, blocks until
    /// woken by `pylond` (or VM shutdown), and restores `VCPU_STATE_RUNNING`. Returns `true` if
    /// the vCPU parked and woke up.
    ///
    /// A park in the VMM also ends early, still `PARKED`, when a signal interrupts it and
    /// `interrupted` says the run loop has to act on it (a pause, an NMI or a kill). It then
    /// returns `true` too, and the run loop calls `continue_park_in_vmm` before its next
    /// `KVM_RUN` (`spec/12-snapshot-restore.md` §3.2).
    ///
    /// The request comes from the shared page's `state`, the revocation, its deadline and the
    /// tag from the `PylonHostPage`, which the guest can't write. The VMM writes what it
    /// publishes to both: `pylond` reads the host page, the guest its copy.
    ///
    /// Before parking, publishes the guest's armed TSC-deadline timer (`read_guest_timer`, in
    /// guest TSC) as `park_timer_deadline_tsc` in host TSC, so `pylond` can give the vCPU a
    /// core back when the timer is due: a parked vCPU's timer interrupt can't fire. A timer
    /// that fired but that the guest hasn't re-armed (`KvmParkOp::AwaitsTimerRearm`) is
    /// published as due now.
    ///
    /// With `park=kvm`, the vCPU parks inside KVM instead (`spec/08-park-in-kvm.md`):
    /// `vcpu_op` sets it halted and this returns at once, so the run loop's next `KVM_RUN`
    /// sleeps in KVM until an interrupt or a signal. An interrupt runs the guest again without
    /// an exit; `state` stays `PARKED`. After each later exit, the vCPU becomes runnable and
    /// `RUNNING` only once `pylond` has written its wake `EventFd`. A vCPU that the guest or a
    /// revocation parked (not a boot park) also becomes runnable, still `PARKED`, once it has
    /// been parked for `PARK_IN_KVM_BOUND`: the guest may have armed no timer, and may queue
    /// work on a CPU it thinks is running without waking it (§3.6).
    pub fn check_and_park_vcpu(
        &self,
        vcpu_id: u32,
        read_guest_timer: impl FnOnce() -> Option<u64>,
        interrupted: impl Fn() -> bool,
        mut vcpu_op: impl FnMut(KvmParkOp) -> bool,
    ) -> bool {
        // The guest can write `slot`: only its `PARKING` request is read from there, and
        // everything `pylond` acts on is published in `host` first.
        let (Some(slot), Some(host)) = (self.vcpu_slot(vcpu_id), self.host_slot(vcpu_id)) else {
            return false;
        };
        let parked_in_kvm = &self.parked_in_kvm[vcpu_id as usize];

        // Without `pylond`, nothing parks, and a vCPU parked inside KVM runs again
        // (`spec/10-pylond-restart.md` §3.2). A guest's park request is undone, so the guest
        // sees its vCPU running.
        if self.unmanaged.load(Ordering::SeqCst) {
            if slot.state.load(Ordering::Acquire) == VCPU_STATE_PARKING {
                slot.state.store(VCPU_STATE_RUNNING, Ordering::Release);
            }
            if !parked_in_kvm.load(Ordering::Relaxed) {
                return false;
            }
            self.stop_park_bound(vcpu_id);
            if !vcpu_op(KvmParkOp::Run) {
                warn!("Pylon: failed to make parked vCPU {vcpu_id} runnable");
            }
            parked_in_kvm.store(false, Ordering::Relaxed);
            host.park_timer_deadline_tsc.store(0, Ordering::Relaxed);
            slot.park_timer_deadline_tsc.store(0, Ordering::Relaxed);
            host.state.store(VCPU_STATE_RUNNING, Ordering::Release);
            slot.state.store(VCPU_STATE_RUNNING, Ordering::Release);
            return true;
        }

        if parked_in_kvm.load(Ordering::Relaxed) {
            // Parked inside KVM: an exit (an interrupt-woken guest, or `pylond`'s signal) only
            // ends the park once `pylond` assigned a core (`spec/08-park-in-kvm.md` §3.3).
            //
            // A guest park thread that saw the revocation before this vCPU was forced to park
            // writes `PARKING` over `PARKED` once KVM lets the vCPU run, then rings the doorbell,
            // which is this exit. The vCPU is parked already, so the request is done; leaving
            // `PARKING` would hide the vCPU from `pylond`, which only assigns cores to `PARKED`
            // vCPUs (§3.7).
            if slot.state.load(Ordering::Acquire) == VCPU_STATE_PARKING {
                slot.state.store(VCPU_STATE_PARKED, Ordering::Release);
            }
            if self.wake_eventfds[vcpu_id as usize].read().is_err() {
                if self.take_passed_park_bound(vcpu_id) && !vcpu_op(KvmParkOp::Run) {
                    warn!("Pylon: failed to make parked vCPU {vcpu_id} runnable");
                }
                return false;
            }
            self.stop_park_bound(vcpu_id);
            if !vcpu_op(KvmParkOp::Run) {
                warn!("Pylon: failed to make parked vCPU {vcpu_id} runnable");
            }
            parked_in_kvm.store(false, Ordering::Relaxed);
            host.park_timer_deadline_tsc.store(0, Ordering::Relaxed);
            slot.park_timer_deadline_tsc.store(0, Ordering::Relaxed);
            host.state.store(VCPU_STATE_RUNNING, Ordering::Release);
            slot.state.store(VCPU_STATE_RUNNING, Ordering::Release);
            self.notify_engine();
            return true;
        }

        let revoke_requested = host.revoke_requested.load(Ordering::Acquire);
        let decision = if host.park_on_boot.load(Ordering::Acquire) != 0 && revoke_requested == 1 {
            // `pylond` may ask before the guest has booted: after a reboot, it takes back the
            // cores it gave the old guest's vCPUs.
            if self
                .shared_page()
                .telemetry
                .guest_heartbeat
                .load(Ordering::Acquire)
                == 0
            {
                return false;
            }
            ParkDecision::Boot
        } else {
            park_decision(
                slot.state.load(Ordering::Acquire),
                revoke_requested,
                // Ordered by the `revoke_requested` Acquire load: `pylond` stores the deadline
                // before setting `revoke_requested` with Release.
                host.revoke_deadline_tsc.load(Ordering::Relaxed),
                read_host_tsc(),
            )
        };
        if decision == ParkDecision::Continue {
            return false;
        }
        // A halted x86 vCPU with interrupts disabled wouldn't wake for an IPI, so it doesn't
        // park yet; `pylond` signals again (`spec/08-park-in-kvm.md` §3.4). Halting happens
        // before anything is published, so a failure leaves the vCPU running as if it hadn't
        // been asked.
        if self.park() == PylonPark::Kvm
            && !(vcpu_op(KvmParkOp::InterruptsEnabled) && vcpu_op(KvmParkOp::Halt))
        {
            return false;
        }

        host.revoke_requested.store(0, Ordering::Release);
        slot.revoke_requested.store(0, Ordering::Release);
        if decision == ParkDecision::Boot {
            host.park_on_boot.store(0, Ordering::Release);
            slot.park_on_boot.store(0, Ordering::Release);
        }
        // `pylond` takes back the core of a vCPU that parked once its `yield_count` moves. Only
        // after a reboot can a boot park give one back: the old guest's.
        if decision != ParkDecision::Boot
            || host.assigned_pcpu.load(Ordering::Acquire) != PCPU_UNASSIGNED
        {
            let yields = host
                .yield_count
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            slot.yield_count.store(yields, Ordering::Relaxed);
        }
        if decision != ParkDecision::Boot {
            slot.last_yield_tsc
                .store(read_host_tsc(), Ordering::Relaxed);
            if decision == ParkDecision::Forced {
                slot.forced_preempt_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        let guest_timer = read_guest_timer();
        let timer = if guest_timer == Some(0)
            && decision != ParkDecision::Boot
            && self.park() == PylonPark::Vmm
            && vcpu_op(KvmParkOp::AwaitsTimerRearm)
        {
            read_host_tsc()
        } else {
            guest_timer_to_host(guest_timer, slot.guest_tsc_offset.load(Ordering::Relaxed))
        };
        host.park_timer_deadline_tsc.store(timer, Ordering::Relaxed);
        slot.park_timer_deadline_tsc.store(timer, Ordering::Relaxed);
        host.state.store(VCPU_STATE_PARKED, Ordering::Release);
        slot.state.store(VCPU_STATE_PARKED, Ordering::Release);
        self.notify_engine();

        if self.park() == PylonPark::Kvm {
            parked_in_kvm.store(true, Ordering::Relaxed);
            if decision != ParkDecision::Boot {
                self.start_park_bound(vcpu_id);
            }
            return true;
        }

        if self.park_vcpu(vcpu_id, interrupted) {
            self.end_park_in_vmm(vcpu_id);
        } else {
            self.parked_in_vmm[vcpu_id as usize].store(true, Ordering::Relaxed);
        }
        true
    }

    /// Goes on with a park in the VMM that `interrupted` ended early (`check_and_park_vcpu`),
    /// once the run loop has acted on the signal. Returns whether the vCPU may run: `false`
    /// when it is still parked because `interrupted` ended the wait again.
    pub fn continue_park_in_vmm(&self, vcpu_id: u32, interrupted: impl Fn() -> bool) -> bool {
        let Some(parked) = self.parked_in_vmm.get(vcpu_id as usize) else {
            return true;
        };
        if !parked.load(Ordering::Relaxed) {
            return true;
        }
        if !self.park_vcpu(vcpu_id, interrupted) {
            return false;
        }
        parked.store(false, Ordering::Relaxed);
        self.end_park_in_vmm(vcpu_id);
        true
    }

    /// Publishes that a vCPU parked in the VMM runs again, unless the VM is shutting down.
    fn end_park_in_vmm(&self, vcpu_id: u32) {
        let (Some(slot), Some(host)) = (self.vcpu_slot(vcpu_id), self.host_slot(vcpu_id)) else {
            return;
        };
        host.park_timer_deadline_tsc.store(0, Ordering::Relaxed);
        slot.park_timer_deadline_tsc.store(0, Ordering::Relaxed);
        if !self.shutting_down.load(Ordering::Acquire) {
            host.state.store(VCPU_STATE_RUNNING, Ordering::Release);
            slot.state.store(VCPU_STATE_RUNNING, Ordering::Release);
            self.notify_engine();
        }
    }

    /// Starts the bound on a park inside KVM: the vCPU's timer interrupts `KVM_RUN` from
    /// `PARK_IN_KVM_BOUND` on (`spec/08-park-in-kvm.md` §3.6).
    fn start_park_bound(&self, vcpu_id: u32) {
        let bound = &self.park_bounds[vcpu_id as usize];
        let timer = bound.timer.lock().unwrap();
        let Some(timer) = timer.as_ref() else {
            return;
        };
        *bound.deadline.lock().unwrap() = Some(Instant::now() + PARK_IN_KVM_BOUND);
        timer.set(PARK_IN_KVM_BOUND);
    }

    /// Stops the bound on the vCPU's park, if it has passed, and returns whether it had.
    fn take_passed_park_bound(&self, vcpu_id: u32) -> bool {
        let bound = &self.park_bounds[vcpu_id as usize];
        let mut deadline = bound.deadline.lock().unwrap();
        if deadline.is_none_or(|deadline| Instant::now() < deadline) {
            return false;
        }
        *deadline = None;
        if let Some(timer) = bound.timer.lock().unwrap().as_ref() {
            timer.set(Duration::ZERO);
        }
        true
    }

    /// Stops the bound on the vCPU's park, if any.
    fn stop_park_bound(&self, vcpu_id: u32) {
        let bound = &self.park_bounds[vcpu_id as usize];
        if bound.deadline.lock().unwrap().take().is_some()
            && let Some(timer) = bound.timer.lock().unwrap().as_ref()
        {
            timer.set(Duration::ZERO);
        }
    }

    /// Blocks the calling vCPU thread on its per-vCPU wake `EventFd` until signaled by `pylond`
    /// or until VM shutdown is initiated. Returns `false`, without waiting further, when
    /// `interrupted` is set before the wait or when a signal interrupts it: the run loop has to
    /// act on that signal, and Cloud Hypervisor's pause gives up after a second without an
    /// answer, leaving the VM's other vCPUs paused (`spec/12-snapshot-restore.md` §1).
    pub fn park_vcpu(&self, vcpu_id: u32, interrupted: impl Fn() -> bool) -> bool {
        let Some(wake_evt) = self.wake_eventfds.get(vcpu_id as usize) else {
            return true;
        };

        while !self.shutting_down.load(Ordering::Acquire) && !self.unmanaged.load(Ordering::SeqCst)
        {
            // A signal that arrived before the read doesn't interrupt it, so the flags are
            // checked first. The run loop's sender signals again every 10 ms.
            if interrupted() {
                return false;
            }
            match read_eventfd_once(wake_evt) {
                Ok(_) => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        true
    }

    /// Signals `wake_eventfds[vcpu_id]` to wake a parked vCPU thread.
    pub fn wake_vcpu(&self, vcpu_id: u32) -> result::Result<(), Error> {
        let wake_evt = self
            .wake_eventfds
            .get(vcpu_id as usize)
            .ok_or(Error::InvalidVcpuId(vcpu_id))?;
        wake_evt.write(1).map_err(Error::EventFdWrite)
    }

    /// Wakes all parked vCPU threads so they can exit cleanly on VM shutdown.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        for wake_evt in &self.wake_eventfds {
            let _ = wake_evt.write(1);
        }
        for bound in &self.park_bounds {
            if let Some(timer) = bound.timer.lock().unwrap().as_ref() {
                timer.set(Duration::ZERO);
            }
        }
    }
}

/// What `check_and_park_vcpu` asks of the vCPU when it parks, mostly inside KVM
/// (`spec/08-park-in-kvm.md`). The caller runs it with the vCPU locked and returns whether it
/// succeeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvmParkOp {
    /// Whether the guest can take an interrupt now (`RFLAGS.IF` on x86_64; always on aarch64,
    /// where `WFI` wakes on a masked interrupt).
    InterruptsEnabled,
    /// Make the vCPU halted (x86_64) or suspended (aarch64), so `KVM_RUN` sleeps until an
    /// interrupt or a signal.
    Halt,
    /// Make the vCPU runnable again.
    Run,
    /// Whether the guest still has to handle a timer that fired (`awaits_timer_rearm` on x86_64,
    /// `vtimer_awaits_rearm` on aarch64). Only asked for a park in the VMM.
    AwaitsTimerRearm,
}

/// Whether a vCPU whose `IA32_TSC_DEADLINE` reads 0 still has to run to handle its timer and
/// arm the next one. KVM clears the MSR when it injects the timer interrupt, so 0 doesn't mean
/// that the guest needs no timer.
///
/// The interrupt may be in neither the IRR nor the ISR by then: Linux sends the EOI before it
/// arms the next timer. So a runnable vCPU always counts. A halted one only counts with the
/// interrupt in the IRR: otherwise it waits for something else. `pylond`'s kick wakes a vCPU
/// that halted with interrupts enabled before it parks, so a halted one waits with them
/// disabled, as Linux does for a contended spinlock. The vCPU that holds the lock publishes its
/// own timer.
#[cfg(all(target_arch = "x86_64", feature = "kvm"))]
fn awaits_timer_rearm(mp_state: u32, lapic_reg: impl Fn(usize) -> u32) -> bool {
    use hypervisor::kvm::kvm_bindings::{KVM_MP_STATE_HALTED, KVM_MP_STATE_RUNNABLE};

    const APIC_IRR: usize = 0x200;
    const APIC_LVTT: usize = 0x320;
    const LVT_MASKED: u32 = 1 << 16;
    const LVT_TIMER_MODE_MASK: u32 = 0b11 << 17;
    const LVT_TIMER_TSC_DEADLINE: u32 = 0b10 << 17;

    let lvtt = lapic_reg(APIC_LVTT);
    if lvtt & (LVT_MASKED | LVT_TIMER_MODE_MASK) != LVT_TIMER_TSC_DEADLINE {
        return false;
    }
    let vector = lvtt & 0xff;
    match mp_state {
        KVM_MP_STATE_RUNNABLE => true,
        KVM_MP_STATE_HALTED => {
            lapic_reg(APIC_IRR + 0x10 * (vector / 32) as usize) & (1 << (vector % 32)) != 0
        }
        _ => false,
    }
}

/// Runs `op` on `vcpu` (see `KvmParkOp`). Only KVM has the states it needs.
pub fn kvm_park_op(vcpu: &dyn Vcpu, op: KvmParkOp) -> bool {
    #[cfg(feature = "kvm")]
    {
        use hypervisor::MpState;
        use hypervisor::kvm::{kvm_bindings, kvm_mp_state};

        let mp_state = |mp_state| MpState::Kvm(kvm_mp_state { mp_state });
        match op {
            #[cfg(target_arch = "x86_64")]
            KvmParkOp::InterruptsEnabled => {
                const X86_EFLAGS_IF: u64 = 1 << 9;
                vcpu.get_regs()
                    .is_ok_and(|regs| regs.get_rflags() & X86_EFLAGS_IF != 0)
            }
            #[cfg(not(target_arch = "x86_64"))]
            KvmParkOp::InterruptsEnabled => true,
            #[cfg(target_arch = "x86_64")]
            KvmParkOp::Halt => vcpu
                .set_mp_state(mp_state(kvm_bindings::KVM_MP_STATE_HALTED))
                .is_ok(),
            #[cfg(not(target_arch = "x86_64"))]
            KvmParkOp::Halt => vcpu
                .set_mp_state(mp_state(kvm_bindings::KVM_MP_STATE_SUSPENDED))
                .is_ok(),
            KvmParkOp::Run => vcpu
                .set_mp_state(mp_state(kvm_bindings::KVM_MP_STATE_RUNNABLE))
                .is_ok(),
            #[cfg(target_arch = "x86_64")]
            KvmParkOp::AwaitsTimerRearm => match (vcpu.get_mp_state(), vcpu.get_lapic()) {
                (Ok(MpState::Kvm(state)), Ok(lapic)) => {
                    awaits_timer_rearm(state.mp_state, |reg| lapic.get_klapic_reg(reg))
                }
                _ => false,
            },
            #[cfg(target_arch = "aarch64")]
            KvmParkOp::AwaitsTimerRearm => vcpu
                .get_vtimer()
                .is_ok_and(|(ctl, _)| vtimer_awaits_rearm(ctl)),
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            KvmParkOp::AwaitsTimerRearm => false,
        }
    }
    #[cfg(not(feature = "kvm"))]
    {
        let _ = (vcpu, op);
        false
    }
}

/// Outcome of the post-exit park decision (`spec/06-guest-kick-path.md` §4.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParkDecision {
    /// Keep running the vCPU.
    Continue,
    /// The guest asked to park (`VCPU_STATE_PARKING`), with or without a revocation.
    Cooperative,
    /// A revocation's grace period ran out without the guest's consent.
    Forced,
    /// `pylond` asked for the initial park of a vCPU tagged `park_on_boot`.
    Boot,
}

/// Decides whether a vCPU that just exited to userspace parks, from its slot's `state`,
/// `revoke_requested` and `revoke_deadline_tsc`, and the current host TSC.
fn park_decision(state: u8, revoke_requested: u8, deadline_tsc: u64, now_tsc: u64) -> ParkDecision {
    if state == VCPU_STATE_PARKING {
        ParkDecision::Cooperative
    } else if revoke_requested == 1 && now_tsc >= deadline_tsc {
        ParkDecision::Forced
    } else {
        ParkDecision::Continue
    }
}

/// Sends `SIGRTMIN`, which interrupts `KVM_RUN` (`vmm/src/cpu.rs`), to thread `tid` of this
/// process.
fn signal_own_thread(tid: u32) {
    // SAFETY: `getpid` has no preconditions, and `tgkill` only signals `tid` if it is a
    // thread of this process, whose `SIGRTMIN` handler does nothing.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_tgkill,
            libc::getpid(),
            tid as libc::pid_t,
            SIGRTMIN(),
        )
    };
    if ret != 0 {
        warn!(
            "Pylon: failed to signal vCPU thread {tid}: {}",
            io::Error::last_os_error()
        );
    }
}

/// Empties `evt` without blocking, whether or not it is non-blocking.
/// Reads `evt` once. Unlike `EventFd::read`, whose `read_exact` retries a read that a signal
/// interrupted, it returns `ErrorKind::Interrupted` then, so a parked vCPU thread sees the
/// signal.
fn read_eventfd_once(evt: &EventFd) -> io::Result<u64> {
    let mut buf = [0u8; size_of::<u64>()];
    // SAFETY: reads at most `buf.len()` bytes into `buf` from a valid file descriptor.
    let n = unsafe { libc::read(evt.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize != buf.len() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(u64::from_ne_bytes(buf))
}

fn drain_eventfd(evt: &EventFd) {
    let mut pollfd = libc::pollfd {
        fd: evt.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pollfd` is valid for the call, which waits for nothing (timeout 0).
    if unsafe { libc::poll(&mut pollfd, 1, 0) } == 1 && pollfd.revents & libc::POLLIN != 0 {
        let _ = evt.read();
    }
}

/// The `PylonHostPage` in the shared memory file that starts at `shared_page`.
fn host_page_ptr(shared_page: NonNull<PylonSharedPage>) -> *mut PylonHostPage {
    shared_page
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(PYLON_HOST_PAGE_OFFSET)
        .cast()
}

/// Reads the host counter, the clock `pylond` writes `revoke_deadline_tsc` in: the TSC on x86_64,
/// `CNTVCT_EL0` on aarch64.
fn read_host_tsc() -> u64 {
    read_counter()
}

/// Measures guest counter minus host counter (wrapping) by reading the guest counter between two
/// host counter reads. KVM computes a host-initiated read (`IA32_TSC` on x86_64,
/// `KVM_REG_ARM_TIMER_CNT` on aarch64) from the host counter at the time of the read, so the
/// error is about half the ioctl's duration. Returns `None` if the guest TSC
/// can't be read, or if the result is 0, which `guest_tsc_offset` reserves for "unknown".
fn measure_guest_tsc_offset(read_guest_tsc: impl FnOnce() -> Option<u64>) -> Option<u64> {
    let before = read_host_tsc();
    let guest = read_guest_tsc()?;
    let after = read_host_tsc();
    if before == 0 || after < before {
        return None;
    }
    let offset = guest.wrapping_sub(before + (after - before) / 2);
    (offset != 0).then_some(offset)
}

/// Converts a guest timer deadline (in the guest counter) to the host counter for
/// `park_timer_deadline_tsc`. Returns 0 if no timer is armed (0) or the offset is unknown.
fn guest_timer_to_host(guest_deadline: Option<u64>, guest_tsc_offset: u64) -> u64 {
    match guest_deadline {
        Some(deadline) if deadline != 0 && guest_tsc_offset != 0 => {
            // A host TSC of 0 means "no timer", so a deadline that maps exactly there is
            // moved by one cycle.
            deadline.wrapping_sub(guest_tsc_offset).max(1)
        }
        _ => 0,
    }
}

/// Reads one MSR of `vcpu`. Called from the vCPU's own thread, outside `KVM_RUN`.
#[cfg(target_arch = "x86_64")]
fn read_guest_msr(vcpu: &dyn Vcpu, index: u32) -> Option<u64> {
    let mut msrs = vec![MsrEntry { index, data: 0 }];
    match vcpu.get_msrs(&mut msrs) {
        Ok(1) => Some(msrs[0].data),
        _ => None,
    }
}

/// Reads the guest's TSC (`IA32_TSC`), for `PylonVmmState::on_vcpu_thread_start`.
#[cfg(target_arch = "x86_64")]
pub fn read_guest_tsc(vcpu: &dyn Vcpu) -> Option<u64> {
    read_guest_msr(vcpu, msr_index::MSR_IA32_TSC)
}

/// Reads the guest's armed TSC-deadline timer (`IA32_TSC_DEADLINE`, 0 if none), for
/// `PylonVmmState::check_and_park_vcpu`. Needs the in-kernel local APIC; without it the
/// read fails and no timer is published.
#[cfg(target_arch = "x86_64")]
pub fn read_guest_tsc_deadline(vcpu: &dyn Vcpu) -> Option<u64> {
    read_guest_msr(vcpu, msr_index::MSR_IA32_TSC_DEADLINE)
}

/// Reads the guest's virtual counter (`CNTVCT_EL0`), for `PylonVmmState::on_vcpu_thread_start`.
#[cfg(all(target_arch = "aarch64", feature = "kvm"))]
pub fn read_guest_tsc(vcpu: &dyn Vcpu) -> Option<u64> {
    vcpu.get_cntvct().ok()
}

/// The guest's armed EL1 virtual timer as a deadline in the guest counter, or 0 if none is armed,
/// from `CNTV_CTL_EL0` and `CNTV_CVAL_EL0`. The timer fires when `ENABLE` (bit 0) is set,
/// `IMASK` (bit 1) is clear and the counter reaches the compare value.
#[cfg(any(all(target_arch = "aarch64", feature = "kvm"), test))]
fn vtimer_deadline(ctl: u64, cval: u64) -> u64 {
    const ENABLE: u64 = 1 << 0;
    const IMASK: u64 = 1 << 1;
    if ctl & ENABLE != 0 && ctl & IMASK == 0 {
        cval
    } else {
        0
    }
}

/// Whether the virtual timer fired and the guest still has to arm the next one, from
/// `CNTV_CTL_EL0`. Linux's interrupt handler sets `IMASK` and leaves `ENABLE` set until it arms
/// the next timer; it clears `ENABLE` when it needs none.
#[cfg(any(all(target_arch = "aarch64", feature = "kvm"), test))]
fn vtimer_awaits_rearm(ctl: u64) -> bool {
    const ENABLE: u64 = 1 << 0;
    const IMASK: u64 = 1 << 1;
    const ISTATUS: u64 = 1 << 2;
    const FIRED: u64 = ENABLE | IMASK | ISTATUS;
    ctl & FIRED == FIRED
}

/// Reads the guest's armed virtual timer (0 if none), for `PylonVmmState::check_and_park_vcpu`.
#[cfg(all(target_arch = "aarch64", feature = "kvm"))]
pub fn read_guest_tsc_deadline(vcpu: &dyn Vcpu) -> Option<u64> {
    let (ctl, cval) = vcpu.get_vtimer().ok()?;
    Some(vtimer_deadline(ctl, cval))
}

/// No guest counter is published where the hypervisor backend can't read it.
#[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", feature = "kvm"))))]
pub fn read_guest_tsc(_vcpu: &dyn Vcpu) -> Option<u64> {
    None
}

/// No guest timer is published where the hypervisor backend can't read it.
#[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", feature = "kvm"))))]
pub fn read_guest_tsc_deadline(_vcpu: &dyn Vcpu) -> Option<u64> {
    None
}

/// Whether `PR_SCHED_CORE` failing with `err` means the vCPU should run without core
/// scheduling, for `vmm/src/cpu.rs`. Only with `--pylon`, and only for `EPERM`: that is what
/// `pylond`'s guard answers while `scx_pylon` is attached to a kernel without the `sched_ext`
/// core-scheduling fixes (issue #15). `scx_pylon` then keeps the VM's vCPU threads apart from
/// their SMT siblings instead. Warns once per process.
pub fn core_scheduling_refused(err: &io::Error) -> bool {
    let Some(state) = global_state() else {
        return false;
    };
    if !refused_by_guard(err) {
        return false;
    }
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        warn!(
            "Pylon: core scheduling refused (EPERM), as pylond's guard does on kernels without \
             the sched_ext core-scheduling fixes (pylon#15); VM {} runs without it, and \
             scx_pylon keeps its vCPU threads apart from their SMT siblings",
            state.config.vm_id
        );
    }
    true
}

/// The part of `core_scheduling_refused` that doesn't depend on `--pylon`.
fn refused_by_guard(err: &io::Error) -> bool {
    err.raw_os_error() == Some(libc::EPERM)
}

/// Hook for `CpuManager::new` (`vmm/src/cpu.rs`): rejects `--pylon` on a hypervisor backend that
/// can't support it, so it fails at start-up instead of silently never forcing a park. MSHV on
/// aarch64 can't read the guest's counter or timer (`spec/07-aarch64-support.md` §4.2).
///
/// Also rejects `park=kvm` on a backend other than KVM, which has no halted state to park in.
pub fn check_hypervisor(hypervisor_type: HypervisorType) -> result::Result<(), Error> {
    let Some(state) = global_state() else {
        return Ok(());
    };
    #[cfg(feature = "mshv")]
    if cfg!(target_arch = "aarch64") && hypervisor_type == HypervisorType::Mshv {
        return Err(Error::UnsupportedHypervisor);
    }
    check_park(state.park(), hypervisor_type)
}

/// Whether `park` works on `hypervisor_type`.
fn check_park(park: PylonPark, hypervisor_type: HypervisorType) -> result::Result<(), Error> {
    #[cfg(feature = "kvm")]
    if hypervisor_type == HypervisorType::Kvm {
        return Ok(());
    }
    let _ = hypervisor_type;
    if park == PylonPark::Kvm {
        return Err(Error::ParkInKvmNeedsKvm);
    }
    Ok(())
}

/// Creates the shared memory file: a `memfd`, `PYLON_SHM_FILE_SIZE` bytes long, sealed so its
/// size never changes. It has no path another user could open, replace or truncate, and
/// `pylond` refuses a file whose size isn't sealed: shrinking it would make every process
/// that maps it fault.
fn create_shm_memfd(vm_id: u64) -> result::Result<File, Error> {
    let name =
        CString::new(format!("pylon-vm{vm_id}")).map_err(|err| Error::ShmOpen(err.into()))?;
    // SAFETY: `name` is a valid NUL-terminated string, and the flags are valid.
    let fd =
        unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if fd < 0 {
        return Err(Error::ShmOpen(io::Error::last_os_error()));
    }
    // SAFETY: `fd` is a new file descriptor that nothing else owns.
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(PYLON_SHM_FILE_SIZE as u64)
        .map_err(Error::ShmSetLen)?;
    // SAFETY: `F_ADD_SEALS` takes an integer of seal flags on a valid file descriptor.
    let ret = unsafe {
        libc::fcntl(
            file.as_raw_fd(),
            libc::F_ADD_SEALS,
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
        )
    };
    if ret < 0 {
        return Err(Error::ShmSeal(io::Error::last_os_error()));
    }
    Ok(file)
}

/// Initializes and installs the process-global `PylonVmmState`.
pub fn configure_global(
    config: &PylonConfig,
    boot_vcpus: u32,
    max_vcpus: u32,
) -> result::Result<Arc<PylonVmmState>, Error> {
    let state = PylonVmmState::new(config, boot_vcpus, max_vcpus)?;
    let mut guard = GLOBAL_PYLON_STATE.lock().unwrap();
    if let Some(prev) = guard.take() {
        prev.shutdown();
    }
    *guard = Some(Arc::clone(&state));
    Ok(state)
}

/// Installs the process-global `PylonVmmState` for a VM about to be created, from its
/// configuration (`VmConfig.pylon`): at boot, at a reboot and at a restore
/// (`spec/12-snapshot-restore.md` §3.1). A reboot keeps the state: `pylond` and the
/// `pylon-kick` device hold its `EventFd`s, and it is registered already. A VM without `pylon`
/// has none.
pub fn configure_for_vm(
    config: Option<&PylonConfig>,
    boot_vcpus: u32,
    max_vcpus: u32,
    hypervisor_type: HypervisorType,
) -> result::Result<(), Error> {
    let Some(config) = config else {
        clear_global_state();
        return Ok(());
    };
    let mut config = config.clone();
    let fixed_gpa = config.gpa.take();
    config
        .park
        .get_or_insert(PylonPark::for_hypervisor(hypervisor_type));
    let state = match global_state() {
        Some(state) if state.serves(&config, boot_vcpus, max_vcpus) => state,
        _ => configure_global(&config, boot_vcpus, max_vcpus)?,
    };
    *state.fixed_gpa.lock().unwrap() = fixed_gpa;
    Ok(())
}

/// Hook for `Vm::new` (`vmm/src/vm.rs`) for a VM that boots rather than being restored: its
/// guest finds the shared page in `pylon-kick`'s BAR, so a fixed address left in the
/// configuration no longer applies (`PylonConfig::gpa`). At a reboot, whose Pylon state stays, it
/// also clears what the old guest left in it (`PylonVmmState::reset_for_reboot`).
pub fn prepare_boot(config: &mut PylonConfig) {
    if let Some(state) = global_state() {
        state.reset_for_reboot();
    }
    if let Some(gpa) = config.gpa.take() {
        info!("Pylon: the shared page moves from GPA {gpa:#x} to pylon-kick's BAR");
    }
}

/// Returns the active global `PylonVmmState`, if `--pylon` was configured.
pub fn global_state() -> Option<Arc<PylonVmmState>> {
    GLOBAL_PYLON_STATE.lock().unwrap().as_ref().map(Arc::clone)
}

/// Hook for `vm_receive_config` (`vmm/src/lib.rs`): installs the Pylon state of a VM that a live
/// migration brings, with its registration deferred until its state is restored
/// (`spec/13-live-migration.md` §3.1). A state left from an earlier VM is replaced.
pub fn configure_for_migrated_vm(
    config: Option<&PylonConfig>,
    boot_vcpus: u32,
    max_vcpus: u32,
    hypervisor_type: HypervisorType,
) -> result::Result<(), Error> {
    clear_global_state();
    configure_for_vm(config, boot_vcpus, max_vcpus, hypervisor_type)?;
    if let Some(state) = global_state() {
        state.defer_registration();
    }
    Ok(())
}

/// Hook for `vm_receive_state` (`vmm/src/lib.rs`): registers a migrated VM once its state is
/// restored, and returns why it couldn't (`PylonVmmState::register_and_wait`).
pub fn register_migrated_vm() -> result::Result<(), Error> {
    global_state().map_or(Ok(()), |state| state.register_and_wait())
}

/// Hook for a live migration's source (`vmm/src/lib.rs`): leaves `pylond` before the VM's
/// state is sent (`PylonVmmState::leave`).
pub fn leave_pylond() {
    if let Some(state) = global_state() {
        state.leave();
    }
}

/// Hook for a live migration's source whose VM stays (`vmm/src/lib.rs`): joins `pylond` again
/// (`PylonVmmState::rejoin`).
pub fn rejoin_pylond(retry_taken: bool) {
    if let Some(state) = global_state() {
        state.rejoin(retry_taken);
    }
}

/// Clears and shuts down any installed global `PylonVmmState`.
pub fn clear_global_state() {
    if let Some(prev) = GLOBAL_PYLON_STATE.lock().unwrap().take() {
        prev.shutdown();
    }
}

/// Makes an unregistered guest region of `mapping`, with a memory slot of its own.
fn guest_region(
    mapping: MmapRegion<AtomicBitmap>,
    gpa: GuestAddress,
    vm: &Arc<dyn Vm>,
    memory_slots: &Arc<MemorySlotAllocator>,
) -> result::Result<GuestRegion, Error> {
    GuestRegion::from_mmap(
        mapping,
        gpa,
        Arc::clone(vm),
        Arc::clone(memory_slots),
        false,
        false,
        false,
        MemoryVisibility::Shared,
    )
    .map_err(|e| Error::GuestRegionNew(gpa.0, e))
}

/// Hook for `MemoryManager::new` (`vmm/src/memory_manager.rs`): if `--pylon` is active,
/// registers the VM with `pylond`, unless it is a live migration's destination, which registers
/// later. It maps the shared page first if that is at a fixed address (`PylonConfig::gpa`);
/// otherwise `pylon-kick` maps it. The returned region must live as long as the VM.
pub fn setup_memory_region(
    vm: &Arc<dyn Vm>,
    memory_slots: &Arc<MemorySlotAllocator>,
) -> result::Result<Option<Arc<GuestRegion>>, Error> {
    if let Some(state) = global_state() {
        let region = state
            .fixed_gpa()
            .map(|gpa| state.setup_gpa_mapping(gpa, vm, memory_slots))
            .transpose()?;
        state.register();
        if state.park() == PylonPark::Kvm
            && let Err(e) = vm.set_halt_poll_ns(PARK_IN_KVM_HALT_POLL_NS)
        {
            warn!("Pylon: failed to turn halt polling off: {e}");
        }
        Ok(region)
    } else {
        Ok(None)
    }
}

/// Hook for `CpuManager::start_vcpu` (`vmm/src/cpu.rs`): registers `gettid()`, measures the
/// guest TSC offset, and parks vCPUs with `vcpu_id >= initial_active_vcpus`.
pub fn on_vcpu_thread_start(vcpu_id: u32, read_guest_tsc: impl FnOnce() -> Option<u64>) {
    if let Some(state) = global_state() {
        state.on_vcpu_thread_start(vcpu_id, read_guest_tsc);
    }
}

/// Hook for the `vcpu.run()` exit loop (`vmm/src/cpu.rs`): parks the vCPU thread if the
/// guest asked to or a revocation's deadline passed. `read_guest_timer` is only called then,
/// and `vcpu_op` only when parking inside KVM. `interrupted` says whether the run loop has a
/// signal to act on, which ends a park in the VMM early.
pub fn check_and_park_vcpu(
    vcpu_id: u32,
    read_guest_timer: impl FnOnce() -> Option<u64>,
    interrupted: impl Fn() -> bool,
    vcpu_op: impl FnMut(KvmParkOp) -> bool,
) -> bool {
    if let Some(state) = global_state() {
        state.check_and_park_vcpu(vcpu_id, read_guest_timer, interrupted, vcpu_op)
    } else {
        false
    }
}

/// Hook for `Vcpu::snapshot` (`vmm/src/cpu.rs`): saves a vCPU that Pylon parked inside KVM as
/// runnable. Pylon halted it, not the guest, and the guest resumes at the same instruction. A
/// restored copy saved halted would wait for an interrupt, unmanaged, with nothing to end the
/// park (`spec/12-snapshot-restore.md` §3.3). The running VM isn't changed.
#[cfg(all(feature = "kvm", any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn save_parked_vcpu_as_runnable(vcpu_id: u32, state: &mut hypervisor::CpuState) {
    use hypervisor::kvm::{kvm_bindings, kvm_mp_state};

    if !global_state().is_some_and(|pylon| pylon.is_parked_in_kvm(vcpu_id)) {
        return;
    }
    #[allow(irrefutable_let_patterns, reason = "with KVM the only backend")]
    if let hypervisor::CpuState::Kvm(state) = state {
        let runnable = kvm_mp_state {
            mp_state: kvm_bindings::KVM_MP_STATE_RUNNABLE,
        };
        state.mp_state = runnable;
    }
}

/// Without KVM, no vCPU parks inside KVM.
#[cfg(not(all(feature = "kvm", any(target_arch = "x86_64", target_arch = "aarch64"))))]
pub fn save_parked_vcpu_as_runnable(_vcpu_id: u32, _state: &mut hypervisor::CpuState) {}

/// Hook for `Vcpu::restore` (`vmm/src/cpu.rs`), before the saved state is set: refuses to
/// restore a Pylon VM's vCPU whose saved TSC rate differs from `host_khz`, the rate of a new
/// vCPU on this host, by more than KVM's tolerance. KVM would scale the guest's TSC, and
/// `pylond`, which converts the guest's timer deadlines with an offset only, would place them
/// wrongly (`spec/13-live-migration.md` §3.5). A state without a rate passes.
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
pub fn check_counter_rate(
    host_khz: Option<u32>,
    state: &hypervisor::CpuState,
) -> result::Result<(), Error> {
    if global_state().is_none() {
        return Ok(());
    }
    #[allow(irrefutable_let_patterns, reason = "with KVM the only backend")]
    let hypervisor::CpuState::Kvm(state) = state else {
        return Ok(());
    };
    match (state.tsc_khz, host_khz) {
        (Some(saved_khz), Some(host_khz)) if !tsc_rates_match(saved_khz, host_khz) => {
            Err(Error::CounterRate {
                saved_khz,
                host_khz,
            })
        }
        _ => Ok(()),
    }
}

/// Whether KVM runs a vCPU saved with a `saved_khz` TSC at the host's `host_khz` unscaled.
#[cfg(all(feature = "kvm", target_arch = "x86_64"))]
fn tsc_rates_match(saved_khz: u32, host_khz: u32) -> bool {
    u64::from(saved_khz.abs_diff(host_khz)) * 1_000_000
        <= TSC_RATE_TOLERANCE_PPM * u64::from(host_khz)
}

/// Hook for `CpuManager::shutdown` (`vmm/src/cpu.rs`): wakes any Pylon-parked vCPU threads.
pub fn shutdown_all() {
    if let Some(state) = global_state() {
        state.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    #[cfg(feature = "kvm")]
    use std::sync::atomic::AtomicU32;
    use std::{fs, thread};

    use pylon_abi::VCPU_STATE_WAKING;
    use tempfile::TempDir;
    #[cfg(feature = "kvm")]
    use vm_memory::{Address, GuestAddressSpace, GuestMemoryRegion};
    use vmm_sys_util::signal::register_signal_handler;

    use super::*;

    /// Asks the VMM to park `vcpu_id`, forcibly from `deadline_tsc` on, as `pylond` does: in the
    /// host page, and in the guest's copy.
    fn request_park(state: &PylonVmmState, vcpu_id: u32, deadline_tsc: u64) {
        let host = state.host_slot(vcpu_id).unwrap();
        host.revoke_deadline_tsc
            .store(deadline_tsc, Ordering::Relaxed);
        host.revoke_requested.store(1, Ordering::Release);
        let slot = state.vcpu_slot(vcpu_id).unwrap();
        slot.revoke_deadline_tsc
            .store(deadline_tsc, Ordering::Relaxed);
        slot.revoke_requested.store(1, Ordering::Release);
    }

    /// A memory slot allocator whose first slot is 1, after the test guest's code at slot 0.
    #[cfg(feature = "kvm")]
    fn test_memory_slots() -> Arc<MemorySlotAllocator> {
        Arc::new(MemorySlotAllocator::new(
            Arc::new(AtomicU32::new(1)),
            Arc::new(Mutex::new(Vec::new())),
        ))
    }

    #[test]
    fn test_pylon_config_parse_valid_and_defaults() {
        let cfg = PylonConfig::parse("").unwrap();
        assert_eq!(cfg.socket, None);
        assert_eq!(cfg.gpa, None);
        assert_eq!(cfg.initial_active_vcpus, None);
        assert_eq!(cfg.min_cores, 1);
        assert_eq!(cfg.max_cores, None);
        assert_eq!(cfg.priority_weight, DEFAULT_PRIORITY_WEIGHT);
        assert_eq!(cfg.vm_id, 1);
        assert_eq!(cfg.park, None);

        let full = PylonConfig::parse(
            "socket=/run/pylon/pylond.sock,\
             initial_active_vcpus=2,min_cores=1,max_cores=8,priority_weight=250,vm_id=42,park=vmm",
        )
        .unwrap();
        assert_eq!(full.socket, Some(PathBuf::from("/run/pylon/pylond.sock")));
        assert_eq!(full.initial_active_vcpus, Some(2));
        assert_eq!(full.min_cores, 1);
        assert_eq!(full.max_cores, Some(8));
        assert_eq!(full.priority_weight, 250);
        assert_eq!(full.vm_id, 42);
        assert_eq!(full.park, Some(PylonPark::Vmm));
        let kvm = PylonConfig::parse("park=kvm").unwrap();
        assert_eq!(kvm.park, Some(PylonPark::Kvm));
    }

    #[test]
    fn test_pylon_park_default_and_hypervisor_check() {
        #[cfg(all(feature = "kvm", any(target_arch = "x86_64", target_arch = "aarch64")))]
        assert_eq!(
            PylonPark::for_hypervisor(HypervisorType::Kvm),
            PylonPark::Kvm
        );
        #[cfg(all(
            feature = "kvm",
            not(any(target_arch = "x86_64", target_arch = "aarch64"))
        ))]
        assert_eq!(
            PylonPark::for_hypervisor(HypervisorType::Kvm),
            PylonPark::Vmm
        );
        #[cfg(feature = "mshv")]
        assert_eq!(
            PylonPark::for_hypervisor(HypervisorType::Mshv),
            PylonPark::Vmm
        );

        #[cfg(feature = "kvm")]
        {
            check_park(PylonPark::Kvm, HypervisorType::Kvm).unwrap();
            check_park(PylonPark::Vmm, HypervisorType::Kvm).unwrap();
        }
        #[cfg(feature = "mshv")]
        {
            assert!(matches!(
                check_park(PylonPark::Kvm, HypervisorType::Mshv),
                Err(Error::ParkInKvmNeedsKvm)
            ));
            check_park(PylonPark::Vmm, HypervisorType::Mshv).unwrap();
        }
    }

    /// `--pylon` is part of the VM's configuration, so a snapshot's `config.json` carries it,
    /// and a `pylon` object missing fields takes `--pylon`'s defaults
    /// (`spec/12-snapshot-restore.md` §3.1).
    #[test]
    fn test_pylon_config_serializes_and_takes_defaults() {
        let cfg = PylonConfig::parse(
            "socket=/run/pylon/pylond.sock,vm_id=42,initial_active_vcpus=1,min_cores=0,park=vmm",
        )
        .unwrap();
        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(serde_json::from_str::<PylonConfig>(&json).unwrap(), cfg);

        assert_eq!(
            serde_json::from_str::<PylonConfig>("{}").unwrap(),
            PylonConfig::parse("").unwrap()
        );
        let fork: PylonConfig = serde_json::from_str(r#"{"vm_id": 7, "park": "kvm"}"#).unwrap();
        assert_eq!(fork.vm_id, 7);
        assert_eq!(fork.park, Some(PylonPark::Kvm));
        assert_eq!(fork.gpa, None);
        assert_eq!(fork.min_cores, 1);
    }

    /// v0.0.13 refuses a `gpa` that is `null`, but takes its default for a missing one, so the
    /// field is always there (`spec/12-snapshot-restore.md` §3.1). One that v0.0.13 saved has
    /// the page's address.
    #[test]
    fn test_pylon_config_gpa_across_versions() {
        let mut cfg = PylonConfig::parse("").unwrap();
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json.get("gpa"), Some(&serde_json::Value::Null));

        let old: PylonConfig = serde_json::from_str(r#"{"gpa": 4276027392}"#).unwrap();
        assert_eq!(old.gpa, Some(PYLON_DEFAULT_GPA));
        // Saved again before a reboot, it stays.
        let json = serde_json::to_string(&old).unwrap();
        assert_eq!(serde_json::from_str::<PylonConfig>(&json).unwrap(), old);

        cfg.gpa = old.gpa;
        prepare_boot(&mut cfg);
        assert_eq!(cfg.gpa, None);
    }

    /// A reboot's new vCPU thread gets its own timer: the old one signals a thread that is gone.
    #[test]
    fn test_reboot_renews_the_park_bound_timer() {
        let state = running_vcpu0_state_parking_in_kvm();
        let id = || {
            let timer = state.park_bounds[0].timer.lock().unwrap();
            timer.as_ref().unwrap().0 as usize
        };
        let old = id();
        state.on_vcpu_thread_start(0, || None);
        assert_ne!(id(), old);
    }

    /// After a reboot, `pylond` must not take the old guest's heartbeat for the new guest's.
    #[test]
    fn test_reboot_clears_what_the_old_guest_left() {
        let cfg = PylonConfig::parse("park=vmm").unwrap();
        let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
        let telemetry = &state.shared_page().telemetry;
        telemetry.guest_heartbeat.store(9, Ordering::Release);
        telemetry.runnable_threads.store(3, Ordering::Release);
        state.parked_in_kvm[0].store(true, Ordering::Relaxed);
        state.parked_in_vmm[0].store(true, Ordering::Relaxed);
        state.wake_eventfds[0].write(1).unwrap();
        state.reset_for_reboot();
        assert!(!state.is_parked_in_kvm(0));
        assert!(!state.parked_in_vmm[0].load(Ordering::Relaxed));
        state.wake_eventfds[0].write(1).unwrap();
        assert_eq!(state.wake_eventfds[0].read().unwrap(), 1);
        assert_eq!(telemetry.guest_heartbeat.load(Ordering::Acquire), 0);
        assert_eq!(telemetry.runnable_threads.load(Ordering::Acquire), 0);
    }

    /// A reboot keeps the VM's Pylon state; another configuration or vCPU count needs a new
    /// one (`configure_for_vm`).
    #[test]
    fn test_pylon_state_serves_the_same_vm_only() {
        let cfg = PylonConfig::parse("vm_id=3,park=vmm").unwrap();
        let state = PylonVmmState::new(&cfg, 2, 4).unwrap();
        assert!(state.serves(&cfg, 2, 4));
        assert!(!state.serves(&cfg, 2, 3));
        assert!(!state.serves(&cfg, 1, 4));
        let other = PylonConfig::parse("vm_id=4,park=vmm").unwrap();
        assert!(!state.serves(&other, 2, 4));
    }

    #[test]
    fn test_pylon_config_parse_errors() {
        // The removed shm option
        assert!(matches!(
            PylonConfig::parse("shm=/dev/shm/vm1-pylon,socket=/run/pylon/pylond.sock"),
            Err(Error::ShmOptionRemoved)
        ));
        // The removed gpa option
        assert!(matches!(
            PylonConfig::parse("gpa=0xfedf0000"),
            Err(Error::GpaOptionRemoved)
        ));
        // Unknown option
        assert!(matches!(
            PylonConfig::parse("unknown_key=1"),
            Err(Error::OptionParse(_))
        ));
        // Unknown park mode
        assert!(matches!(
            PylonConfig::parse("park=host"),
            Err(Error::OptionParse(_))
        ));
    }

    #[test]
    fn test_pylon_vmm_state_shared_page_init() {
        let cfg = PylonConfig::parse("park=vmm,vm_id=77,initial_active_vcpus=2").unwrap();

        let state = PylonVmmState::new(&cfg, 2, 4).unwrap();
        state.set_managed();
        let file_meta = state.shm_file.metadata().unwrap();
        assert_eq!(file_meta.len(), PYLON_SHM_FILE_SIZE as u64);
        // SAFETY: `F_GET_SEALS` only reads the seals of a valid file descriptor.
        let seals = unsafe { libc::fcntl(state.shm_file.as_raw_fd(), libc::F_GET_SEALS) };
        assert_eq!(
            seals,
            libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL
        );
        assert!(state.host_page().header.is_valid());

        let page = state.shared_page();
        assert!(page.header.is_valid());
        assert_eq!(page.header.num_vcpus.load(Ordering::Relaxed), 4);
        assert_eq!(page.header.vm_id.load(Ordering::Relaxed), 77);
        assert_eq!(page.header.tsc_khz.load(Ordering::Relaxed), UNKNOWN_TSC_KHZ);
        assert_eq!(page.telemetry.runnable_threads.load(Ordering::Relaxed), 0);

        for i in 0..4 {
            let slot = state.vcpu_slot(i).unwrap();
            assert_eq!(slot.state.load(Ordering::Relaxed), VCPU_STATE_PARKED);
            assert_eq!(slot.revoke_requested.load(Ordering::Relaxed), 0);
            assert_eq!(slot.host_tid.load(Ordering::Relaxed), 0);
            assert_eq!(slot.assigned_pcpu.load(Ordering::Relaxed), PCPU_UNASSIGNED);
            let host = state.host_slot(i).unwrap();
            assert_eq!(host.state.load(Ordering::Relaxed), VCPU_STATE_PARKED);
            assert_eq!(host.assigned_pcpu.load(Ordering::Relaxed), PCPU_UNASSIGNED);
            assert_eq!(host.host_tid.load(Ordering::Relaxed), 0);
        }
        assert!(state.vcpu_slot(4).is_none());
        assert!(state.host_slot(4).is_none());
    }

    #[test]
    fn test_vcpu_thread_start_tid_and_boot_tag() {
        let cfg = PylonConfig::parse("park=vmm,initial_active_vcpus=1").unwrap();

        let state = PylonVmmState::new(&cfg, 1, 2).unwrap();
        state.set_managed();

        // vCPU 0 is < initial_active_vcpus (1), so it should register TID and enter RUNNING immediately.
        let state_vcpu0 = Arc::clone(&state);
        let handle0 = thread::spawn(move || {
            state_vcpu0.on_vcpu_thread_start(0, || None);
        });
        handle0.join().unwrap();

        let slot0 = state.vcpu_slot(0).unwrap();
        let tid0 = state.host_slot(0).unwrap().host_tid.load(Ordering::Acquire);
        assert_ne!(tid0, 0);
        assert_eq!(slot0.host_tid.load(Ordering::Acquire), tid0);
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);

        // vCPU 1 is >= initial_active_vcpus (1): it registers its thread and is tagged
        // `park_on_boot`, but keeps running, so a guest can bring it online.
        let state_vcpu1 = Arc::clone(&state);
        thread::spawn(move || state_vcpu1.on_vcpu_thread_start(1, || None))
            .join()
            .unwrap();
        let slot1 = state.vcpu_slot(1).unwrap();
        assert_ne!(slot1.host_tid.load(Ordering::Acquire), 0);
        assert_eq!(slot1.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        assert_eq!(slot1.park_on_boot.load(Ordering::Acquire), 1);
        assert_eq!(slot0.park_on_boot.load(Ordering::Acquire), 0);
    }

    /// As the guest agent does once the guest has booted.
    fn report_heartbeat(state: &PylonVmmState) {
        let telemetry = &state.shared_page().telemetry;
        telemetry.guest_heartbeat.store(1, Ordering::Release);
    }

    /// The initial park of a vCPU tagged `park_on_boot` happens when `pylond` asks for it, at
    /// once and whatever the revocation deadline says, and counts as neither a yield nor a
    /// forced park. Until then the vCPU is left alone.
    #[test]
    fn test_boot_park_waits_for_the_request_and_isn_t_a_yield() {
        let cfg = PylonConfig::parse("park=vmm,initial_active_vcpus=1").unwrap();
        let state = PylonVmmState::new(&cfg, 2, 2).unwrap();
        state.set_managed();
        state.on_vcpu_thread_start(1, || None);
        let slot1 = state.vcpu_slot(1).unwrap();

        // Nothing asked: an exit to userspace leaves it running.
        assert!(!state.check_and_park_vcpu(1, || None, || false, |_| false));
        assert_eq!(slot1.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        assert_eq!(slot1.park_on_boot.load(Ordering::Acquire), 1);

        // Asked, with a deadline far in the future (a normal revocation would wait).
        request_park(&state, 1, u64::MAX);
        // Not before the guest has booted.
        assert!(!state.check_and_park_vcpu(1, || None, || false, |_| false));
        assert_eq!(slot1.revoke_requested.load(Ordering::Acquire), 1);
        report_heartbeat(&state);
        assert_eq!(
            park_with_timer_on_worker_and_wake(&state, 1, None),
            (true, 0)
        );
        assert_eq!(slot1.park_on_boot.load(Ordering::Acquire), 0);
        assert_eq!(slot1.yield_count.load(Ordering::Acquire), 0);
        assert_eq!(slot1.forced_preempt_count.load(Ordering::Acquire), 0);

        // The tag is gone: a later request is an ordinary revocation again, which waits for its
        // deadline.
        request_park(&state, 1, u64::MAX);
        assert!(!state.check_and_park_vcpu(1, || None, || false, |_| false));
        assert_eq!(slot1.revoke_requested.load(Ordering::Acquire), 1);
    }

    /// After a reboot, `pylond` still counts the old guest's cores as the new vCPUs'. A boot
    /// park gives such a core back, which `pylond` sees by the `yield_count`.
    #[test]
    fn test_boot_park_gives_back_the_old_guests_core() {
        let cfg = PylonConfig::parse("park=vmm,initial_active_vcpus=1").unwrap();
        let state = PylonVmmState::new(&cfg, 2, 2).unwrap();
        state.set_managed();
        state.on_vcpu_thread_start(1, || None);
        report_heartbeat(&state);
        let host1 = state.host_slot(1).unwrap();
        host1.assigned_pcpu.store(3, Ordering::Release);
        request_park(&state, 1, 0);
        assert_eq!(
            park_with_timer_on_worker_and_wake(&state, 1, None),
            (true, 0)
        );
        assert_eq!(host1.yield_count.load(Ordering::Acquire), 1);
    }

    #[test]
    fn test_park_decision_table() {
        const NOW: u64 = 1_000;
        // A guest that asked to park always parks cooperatively, revocation or not.
        for (revoke, deadline) in [(0, 0), (1, NOW + 1), (1, NOW)] {
            assert_eq!(
                park_decision(VCPU_STATE_PARKING, revoke, deadline, NOW),
                ParkDecision::Cooperative
            );
        }
        // A revocation forces a park only once its deadline has passed.
        assert_eq!(
            park_decision(VCPU_STATE_RUNNING, 1, NOW, NOW),
            ParkDecision::Forced
        );
        assert_eq!(
            park_decision(VCPU_STATE_RUNNING, 1, NOW - 1, NOW),
            ParkDecision::Forced
        );
        assert_eq!(
            park_decision(VCPU_STATE_RUNNING, 1, NOW + 1, NOW),
            ParkDecision::Continue
        );
        // No revocation and no request from the guest: keep running.
        assert_eq!(
            park_decision(VCPU_STATE_RUNNING, 0, 0, NOW),
            ParkDecision::Continue
        );
        assert_eq!(
            park_decision(VCPU_STATE_WAKING, 0, 0, NOW),
            ParkDecision::Continue
        );
    }

    /// Runs `check_and_park_vcpu(vcpu_id)` on a worker thread, waits until the vCPU is parked,
    /// wakes it, and returns whether it reported parking.
    fn park_on_worker_and_wake(state: &Arc<PylonVmmState>, vcpu_id: u32) -> bool {
        park_with_timer_on_worker_and_wake(state, vcpu_id, None).0
    }

    /// Like `park_on_worker_and_wake`, with `guest_timer` as the guest's TSC-deadline timer.
    /// Also returns the `park_timer_deadline_tsc` published while the vCPU was parked.
    fn park_with_timer_on_worker_and_wake(
        state: &Arc<PylonVmmState>,
        vcpu_id: u32,
        guest_timer: Option<u64>,
    ) -> (bool, u64) {
        let slot = state.vcpu_slot(vcpu_id).unwrap();
        let state_worker = Arc::clone(state);
        let worker = thread::spawn(move || {
            state_worker.check_and_park_vcpu(vcpu_id, || guest_timer, || false, |_| false)
        });

        for _ in 0..200 {
            if slot.state.load(Ordering::Acquire) == VCPU_STATE_PARKED {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(slot.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert_eq!(slot.revoke_requested.load(Ordering::Acquire), 0);
        let timer = slot.park_timer_deadline_tsc.load(Ordering::Acquire);

        state.wake_vcpu(vcpu_id).unwrap();
        let parked = worker.join().unwrap();
        assert_eq!(slot.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        assert_eq!(slot.park_timer_deadline_tsc.load(Ordering::Acquire), 0);
        (parked, timer)
    }

    fn running_vcpu0_state() -> Arc<PylonVmmState> {
        let cfg = PylonConfig::parse("park=vmm").unwrap();
        let state = PylonVmmState::new(&cfg, 2, 2).unwrap();
        state.set_managed();
        state.on_vcpu_thread_start(0, || None);
        assert_eq!(
            state.vcpu_slot(0).unwrap().state.load(Ordering::Acquire),
            VCPU_STATE_RUNNING
        );
        state
    }

    /// Like `running_vcpu0_state`, with vCPUs parking inside KVM. vCPU 0 is the calling
    /// thread, which receives its park bound's `SIGRTMIN`, as `vmm/src/cpu.rs` does.
    fn running_vcpu0_state_parking_in_kvm() -> Arc<PylonVmmState> {
        extern "C" fn handle_signal(_: i32, _: *mut libc::siginfo_t, _: *mut libc::c_void) {}
        register_signal_handler(SIGRTMIN(), handle_signal).unwrap();
        let mut cfg = PylonConfig::parse("park=vmm").unwrap();
        cfg.park = Some(PylonPark::Kvm);
        let state = PylonVmmState::new(&cfg, 2, 2).unwrap();
        state.set_managed();
        state.on_vcpu_thread_start(0, || None);
        state
    }

    /// The VMM rings `pylond`'s engine doorbell after publishing a vCPU state, and only while
    /// the engine says it may be asleep (`spec/11-adaptive-engine.md` §3.5).
    #[test]
    fn test_state_changes_ring_the_engine_doorbell_only_while_it_waits() {
        let state = running_vcpu0_state_parking_in_kvm();
        let evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        // SAFETY: `dup` returns a new descriptor for the same eventfd, owned by the `File`.
        let doorbell = unsafe { File::from_raw_fd(libc::dup(evt.as_raw_fd())) };
        state.set_engine_doorbell(Some(doorbell));
        let waiting = &state.host_page().header.engine_waiting;
        let park = || {
            request_park(&state, 0, 0);
            assert!(state.check_and_park_vcpu(0, || None, || false, |_| true));
        };

        // The engine is sweeping: no ring.
        park();
        evt.read().unwrap_err();

        // The engine may sleep: the next published state rings, once.
        state.wake_vcpu(0).unwrap();
        waiting.store(1, Ordering::Relaxed);
        assert!(state.check_and_park_vcpu(0, || None, || false, |_| true));
        assert_eq!(evt.read().unwrap(), 1);
        park();
        assert_eq!(evt.read().unwrap(), 1);

        // Unmanaged, the VMM drops the doorbell.
        state.set_unmanaged();
        state.on_vcpu_thread_start(1, || None);
        evt.read().unwrap_err();
    }

    /// V6 (`spec/11-adaptive-engine.md` §6): however fast a guest asks to park, the VMM rings
    /// `pylond`'s doorbell once per state it publishes. A parked vCPU publishes nothing until
    /// `pylond` wakes it, so the guest can't ring more often than `pylond` assigns cores.
    #[test]
    fn test_a_guest_parking_as_fast_as_it_can_rings_once_per_state() {
        const CYCLES: u64 = 1000;
        let state = running_vcpu0_state_parking_in_kvm();
        let evt = EventFd::new(libc::EFD_NONBLOCK).unwrap();
        // SAFETY: `dup` returns a new descriptor for the same eventfd, owned by the `File`.
        let doorbell = unsafe { File::from_raw_fd(libc::dup(evt.as_raw_fd())) };
        state.set_engine_doorbell(Some(doorbell));
        state
            .host_page()
            .header
            .engine_waiting
            .store(1, Ordering::Relaxed);
        let slot = state.vcpu_slot(0).unwrap();
        let host = state.host_slot(0).unwrap();

        for _ in 0..CYCLES {
            // The guest asks to park: `PARKED`, one ring.
            slot.state.store(VCPU_STATE_PARKING, Ordering::Release);
            assert!(state.check_and_park_vcpu(0, || None, || false, |_| true));
            // Exits while parked, with the guest asking again each time: no state, no ring.
            for _ in 0..10 {
                slot.state.store(VCPU_STATE_PARKING, Ordering::Release);
                assert!(!state.check_and_park_vcpu(0, || None, || false, |_| true));
                assert_eq!(host.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
            }
            // `pylond` assigns a core: `RUNNING`, one ring.
            state.wake_vcpu(0).unwrap();
            assert!(state.check_and_park_vcpu(0, || None, || false, |_| true));
            assert_eq!(host.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        }
        assert_eq!(evt.read().unwrap(), 2 * CYCLES);
    }

    #[test]
    fn test_park_in_kvm_halts_and_runs_again_only_when_woken() {
        let state = running_vcpu0_state_parking_in_kvm();
        let slot0 = state.vcpu_slot(0).unwrap();
        let mut ops = Vec::new();

        // A forced park halts the vCPU and returns at once, without blocking.
        request_park(&state, 0, 0);
        assert!(state.check_and_park_vcpu(
            0,
            || None,
            || false,
            |op| {
                ops.push(op);
                true
            }
        ));
        assert_eq!(ops, [KvmParkOp::InterruptsEnabled, KvmParkOp::Halt]);
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert_eq!(slot0.revoke_requested.load(Ordering::Acquire), 0);
        assert_eq!(slot0.forced_preempt_count.load(Ordering::Relaxed), 1);

        // An exit while parked, from an interrupt-woken guest or a stray signal, changes nothing.
        ops.clear();
        assert!(!state.check_and_park_vcpu(
            0,
            || None,
            || false,
            |op| {
                ops.push(op);
                true
            }
        ));
        assert!(ops.is_empty());
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);

        // Once pylond has assigned a core, the next exit makes the vCPU runnable.
        state.wake_vcpu(0).unwrap();
        assert!(state.check_and_park_vcpu(
            0,
            || None,
            || false,
            |op| {
                ops.push(op);
                true
            }
        ));
        assert_eq!(ops, [KvmParkOp::Run]);
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        assert_eq!(slot0.yield_count.load(Ordering::Relaxed), 1);
    }

    /// A timer that fired is published as due, so `pylond` gives the vCPU a core to handle it.
    #[test]
    fn test_fired_timer_is_published_as_due() {
        for awaits_rearm in [true, false] {
            let state = running_vcpu0_state();
            request_park(&state, 0, 0);
            let before = read_host_tsc();
            let mut ops = Vec::new();
            // `interrupted` ends the park at once, with the vCPU still parked.
            assert!(state.check_and_park_vcpu(
                0,
                || Some(0),
                || true,
                |op| {
                    ops.push(op);
                    awaits_rearm
                }
            ));
            assert_eq!(ops, [KvmParkOp::AwaitsTimerRearm]);
            let timer = state
                .vcpu_slot(0)
                .unwrap()
                .park_timer_deadline_tsc
                .load(Ordering::Acquire);
            if awaits_rearm {
                assert!((before..=read_host_tsc()).contains(&timer));
            } else {
                assert_eq!(timer, 0);
            }
        }
    }

    /// Inside KVM, where KVM fires the timer, the vCPU isn't asked about it.
    #[test]
    fn test_fired_timer_is_ignored_when_parking_in_kvm() {
        let state = running_vcpu0_state_parking_in_kvm();
        let mut ops = Vec::new();
        request_park(&state, 0, 0);
        assert!(state.check_and_park_vcpu(
            0,
            || Some(0),
            || false,
            |op| {
                ops.push(op);
                true
            }
        ));
        assert_eq!(ops, [KvmParkOp::InterruptsEnabled, KvmParkOp::Halt]);
        let slot0 = state.vcpu_slot(0).unwrap();
        assert_eq!(slot0.park_timer_deadline_tsc.load(Ordering::Acquire), 0);
    }

    #[cfg(all(target_arch = "x86_64", feature = "kvm"))]
    #[test]
    fn test_awaits_timer_rearm() {
        use hypervisor::kvm::kvm_bindings::{
            KVM_MP_STATE_HALTED, KVM_MP_STATE_RUNNABLE, KVM_MP_STATE_UNINITIALIZED,
        };

        const TSC_DEADLINE: u32 = 0b10 << 17;
        const ONE_SHOT: u32 = 0;
        const MASKED: u32 = 1 << 16;
        // Vector 0xec is bit 12 of the IRR's last register.
        let awaits = |mp_state, lvtt: u32, irr: u32| {
            awaits_timer_rearm(mp_state, |reg| match reg {
                0x320 => lvtt | 0xec,
                0x270 => irr,
                // A pending `pylond` kick.
                0x210 => 1 << 1,
                _ => 0,
            })
        };

        assert!(awaits(KVM_MP_STATE_RUNNABLE, TSC_DEADLINE, 1 << 12));
        assert!(awaits(KVM_MP_STATE_RUNNABLE, TSC_DEADLINE, 0));
        assert!(awaits(KVM_MP_STATE_HALTED, TSC_DEADLINE, 1 << 12));
        assert!(!awaits(KVM_MP_STATE_HALTED, TSC_DEADLINE, 0));
        assert!(!awaits(KVM_MP_STATE_HALTED, TSC_DEADLINE, 1 << 13));
        assert!(!awaits(KVM_MP_STATE_UNINITIALIZED, TSC_DEADLINE, 1 << 12));
        assert!(!awaits(KVM_MP_STATE_RUNNABLE, ONE_SHOT, 1 << 12));
        assert!(!awaits(
            KVM_MP_STATE_RUNNABLE,
            TSC_DEADLINE | MASKED,
            1 << 12
        ));
    }

    /// Without `pylond`, nothing parks: neither a guest request, which is undone, nor a
    /// revocation (`spec/10-pylond-restart.md` §3.2).
    #[test]
    fn test_unmanaged_vm_parks_no_vcpu() {
        let state = running_vcpu0_state();
        assert!(state.set_unmanaged());
        let slot0 = state.vcpu_slot(0).unwrap();

        slot0.state.store(VCPU_STATE_PARKING, Ordering::Release);
        assert!(!state.check_and_park_vcpu(0, || None, || false, |_| true));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);

        request_park(&state, 0, 0);
        assert!(!state.check_and_park_vcpu(0, || None, || false, |_| true));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        assert_eq!(slot0.yield_count.load(Ordering::Relaxed), 0);
    }

    /// Losing `pylond` wakes a vCPU parked in the VMM, which runs on.
    /// A signal the run loop has to act on, such as a pause, ends a park in the VMM early with
    /// the vCPU still `PARKED`, so Cloud Hypervisor's pause gets its answer. The park goes on
    /// afterwards, and only `pylond`'s wake lets the vCPU run (`spec/12-snapshot-restore.md`
    /// §3.2).
    #[test]
    fn test_a_pause_interrupts_a_park_in_the_vmm_and_the_park_goes_on() {
        use std::os::unix::thread::JoinHandleExt;
        use std::sync::mpsc::{self, RecvTimeoutError};

        extern "C" fn handle_signal(_: i32, _: *mut libc::siginfo_t, _: *mut libc::c_void) {}
        register_signal_handler(SIGRTMIN(), handle_signal).unwrap();
        let state = running_vcpu0_state();
        let slot0 = state.vcpu_slot(0).unwrap();
        let pausing = Arc::new(AtomicBool::new(false));
        request_park(&state, 0, 0);

        let (tx, rx) = mpsc::channel();
        let worker = {
            let (state, pausing) = (Arc::clone(&state), Arc::clone(&pausing));
            thread::spawn(move || {
                let interrupted = || pausing.load(Ordering::SeqCst);
                assert!(state.check_and_park_vcpu(0, || None, interrupted, |_| false));
                tx.send("park ended").unwrap();
                // The run loop pauses here, then goes on with the park before KVM_RUN.
                while !state.continue_park_in_vmm(0, interrupted) {
                    thread::sleep(Duration::from_millis(1));
                }
                tx.send("may run").unwrap();
            })
        };
        for _ in 0..200 {
            if slot0.state.load(Ordering::Acquire) == VCPU_STATE_PARKED {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Timeout)
        );

        // A pause: the flag, then the signal, as `CpuManager::pause` sends them.
        pausing.store(true, Ordering::SeqCst);
        // SAFETY: the worker thread is running, and its handler for the signal is installed.
        unsafe { libc::pthread_kill(worker.as_pthread_t() as _, SIGRTMIN()) };
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Ok("park ended"));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);

        // After the resume, the vCPU stays parked until `pylond` wakes it.
        pausing.store(false, Ordering::SeqCst);
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Timeout)
        );
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        state.wake_vcpu(0).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Ok("may run"));
        worker.join().unwrap();
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        // The park was counted once.
        assert_eq!(slot0.yield_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_losing_pylond_wakes_a_vcpu_parked_in_the_vmm() {
        let state = running_vcpu0_state();
        let slot0 = state.vcpu_slot(0).unwrap();
        request_park(&state, 0, 0);
        let worker = {
            let state = Arc::clone(&state);
            thread::spawn(move || state.check_and_park_vcpu(0, || None, || false, |_| false))
        };
        for _ in 0..200 {
            if slot0.state.load(Ordering::Acquire) == VCPU_STATE_PARKED {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert!(!state.all_vcpus_running());

        assert!(state.set_unmanaged());
        assert!(worker.join().unwrap());
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        assert!(state.all_vcpus_running());
    }

    /// Losing `pylond` signals a vCPU parked inside KVM, whose next exit makes it runnable
    /// without a core assignment, and stops its bound.
    #[test]
    fn test_losing_pylond_runs_a_vcpu_parked_inside_kvm() {
        let state = running_vcpu0_state_parking_in_kvm();
        state.set_managed();
        let slot0 = state.vcpu_slot(0).unwrap();
        request_park(&state, 0, 0);
        assert!(state.check_and_park_vcpu(0, || None, || false, |_| true));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);

        // vCPU 0 is this thread, whose `SIGRTMIN` handler does nothing.
        assert!(state.set_unmanaged());
        let mut ops = Vec::new();
        assert!(state.check_and_park_vcpu(
            0,
            || None,
            || false,
            |op| {
                ops.push(op);
                true
            }
        ));
        assert_eq!(ops, [KvmParkOp::Run]);
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        assert!(!state.park_bounds[0].is_armed());
        assert!(state.all_vcpus_running());
    }

    /// Before registering again, the slots look as at boot: no core, no revocation, the vCPUs
    /// beyond `initial_active_vcpus` tagged for their boot park, and no wake left over.
    #[test]
    fn test_reset_for_registration_starts_the_slots_over() {
        let cfg = PylonConfig::parse("park=vmm,initial_active_vcpus=1").unwrap();
        let state = PylonVmmState::new(&cfg, 3, 3).unwrap();
        state.on_vcpu_thread_start(0, || None);
        state.on_vcpu_thread_start(1, || None);
        for vcpu_id in 0..2 {
            let host = state.host_slot(vcpu_id).unwrap();
            host.park_on_boot.store(0, Ordering::Release);
            host.assigned_pcpu.store(5, Ordering::Release);
            host.revoke_requested.store(1, Ordering::Release);
            state.wake_vcpu(vcpu_id).unwrap();
        }

        state.reset_for_registration();
        for vcpu_id in 0..3 {
            let host = state.host_slot(vcpu_id).unwrap();
            let slot = state.vcpu_slot(vcpu_id).unwrap();
            assert_eq!(host.assigned_pcpu.load(Ordering::Acquire), PCPU_UNASSIGNED);
            assert_eq!(slot.assigned_pcpu.load(Ordering::Acquire), PCPU_UNASSIGNED);
            assert_eq!(host.revoke_requested.load(Ordering::Acquire), 0);
            drain_eventfd(&state.wake_eventfds[vcpu_id as usize]);
        }
        // vCPU 1 has a thread and is beyond `initial_active_vcpus`; vCPU 2 has no thread.
        let boot_park = |vcpu_id| {
            state
                .host_slot(vcpu_id)
                .unwrap()
                .park_on_boot
                .load(Ordering::Acquire)
        };
        assert_eq!((boot_park(0), boot_park(1), boot_park(2)), (0, 1, 0));
        // The wakes written above are gone: a blocking read would hang, so poll instead.
        let mut pollfd = libc::pollfd {
            fd: state.wake_eventfds[1].as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pollfd` is valid for the call, which doesn't wait.
        assert_eq!(unsafe { libc::poll(&mut pollfd, 1, 0) }, 0);
    }

    /// Accepts one registration on `listener`, replies with a session, and returns the
    /// session.
    fn accept_session(listener: &UnixListener) -> UnixStream {
        // Fails, rather than hangs, if the VMM never connects.
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for the VMM to register"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("accept failed: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        let mut buf = [0u8; 512];
        let mut iov = [libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        }];
        let mut fds = [0i32; 8];
        // SAFETY: `iov` points to `buf` and `fds` has room for 8 FDs.
        let (bytes_read, fds_read) = unsafe { stream.recv_with_fds(&mut iov, &mut fds) }.unwrap();
        for &fd in &fds[..fds_read] {
            // SAFETY: closing file descriptors received in this test.
            unsafe { libc::close(fd) };
        }
        let msg: DaemonRegistrationPayload = serde_json::from_slice(&buf[..bytes_read]).unwrap();
        assert!(msg.session);
        (&stream)
            .write_all(b"{\"accepted\":true,\"message\":\"ok\",\"session\":true}\n")
            .unwrap();
        stream
    }

    fn wait_until(what: &str, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The VM is managed while its session lasts, unmanaged once `pylond` closes it, and
    /// registers again when a new `pylond` binds the socket (`spec/10-pylond-restart.md`).
    /// A VMM that started before `pylond` registers once it appears.
    #[test]
    fn test_session_ends_and_the_vm_registers_again() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("pylond.sock");
        let cfg = PylonConfig::parse(&format!("park=vmm,socket={},vm_id=97", sock_path.display()))
            .unwrap();
        let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
        state.on_vcpu_thread_start(0, || None);
        state.register();
        assert!(!state.is_managed());

        // `pylond` starts after the VMM, binding and renaming as it does.
        let tmp_path = dir.path().join("pylond.sock.tmp");
        let listener = UnixListener::bind(&tmp_path).unwrap();
        fs::rename(&tmp_path, &sock_path).unwrap();
        let session = accept_session(&listener);
        wait_until("the VM is managed", || state.is_managed());

        // `pylond` goes away.
        drop(session);
        drop(listener);
        wait_until("the VM is unmanaged", || !state.is_managed());

        // A new `pylond` binds a new socket at the same path.
        fs::remove_file(&sock_path).unwrap();
        let listener = UnixListener::bind(&tmp_path).unwrap();
        fs::rename(&tmp_path, &sock_path).unwrap();
        let session = accept_session(&listener);
        wait_until("the VM is managed again", || state.is_managed());
        drop(session);
        wait_until("the VM is unmanaged again", || !state.is_managed());
    }

    /// A live migration's destination registers only when asked, and finds out whether
    /// `pylond` took it: a missing socket and a refusal are errors, and the VM stays unmanaged
    /// (`spec/13-live-migration.md` §3.2).
    #[test]
    fn test_a_migrated_vm_registers_when_asked_and_reports_the_outcome() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("pylond.sock");
        let new_state = || {
            let cfg =
                PylonConfig::parse(&format!("park=vmm,socket={},vm_id=95", sock_path.display()))
                    .unwrap();
            let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
            state.defer_registration();
            state
        };

        // No `pylond`.
        let state = new_state();
        state.register();
        assert!(matches!(
            state.register_and_wait(),
            Err(Error::DaemonConnect(_))
        ));
        assert!(!state.is_managed());
        // No session to leave, so the receive's error path doesn't wait for one.
        let start = Instant::now();
        state.leave();
        assert!(start.elapsed() < LEAVE_TIMEOUT);

        // A `pylond` that refuses the VM.
        let server = serve_one_registration(
            UnixListener::bind(&sock_path).unwrap(),
            br#"{"accepted":false,"message":"needs scx_pylon"}"#,
        );
        let state = new_state();
        let outcome = state.register_and_wait();
        assert!(
            matches!(&outcome, Err(Error::DaemonRejected(m)) if m == "needs scx_pylon"),
            "{outcome:?}"
        );
        assert!(!state.is_managed());
        let start = Instant::now();
        state.leave();
        assert!(start.elapsed() < LEAVE_TIMEOUT);

        // A `pylond` that holds the `vm_id` for a moment, as an older one does after the
        // source left, and then takes the VM.
        let (_, _, listener) = server.join().unwrap();
        let server = serve_one_registration(
            listener,
            br#"{"accepted":false,"message":"a running VMM already registered this vm_id"}"#,
        );
        let state = new_state();
        let session = thread::spawn({
            let state = Arc::clone(&state);
            move || {
                let (_, _, listener) = server.join().unwrap();
                let session = accept_session(&listener);
                (state.is_managed(), session, listener)
            }
        });
        state.register_and_wait().unwrap();
        assert!(state.is_managed());
        let (_, _session, _listener) = session.join().unwrap();
    }

    /// A live migration's source leaves `pylond` and isn't registered again until it asks
    /// to join (`spec/13-live-migration.md` §3.3).
    #[test]
    fn test_a_vm_leaves_pylond_and_joins_it_again() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("pylond.sock");
        let cfg = PylonConfig::parse(&format!("park=vmm,socket={},vm_id=96", sock_path.display()))
            .unwrap();
        let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
        state.on_vcpu_thread_start(0, || None);
        let listener = UnixListener::bind(&sock_path).unwrap();
        state.register();
        let session = accept_session(&listener);
        wait_until("the VM is managed", || state.is_managed());

        // Leaving closes the session before it returns.
        state.leave();
        assert!(!state.is_managed());
        session
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!((&session).read(&mut [0u8; 8]).unwrap(), 0);

        // No registration while left, even when the socket changes.
        thread::sleep(Duration::from_millis(100));
        assert!(matches!(
            listener.accept(),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock
        ));

        // Joining registers again at once.
        state.rejoin(false);
        let _session = accept_session(&listener);
        wait_until("the VM is managed again", || state.is_managed());
    }

    /// The source of a failed migration keeps trying to join `pylond` while the destination
    /// holds its `vm_id`; a source kept next to a running destination tries once
    /// (`spec/13-live-migration.md` §3.3).
    #[test]
    fn test_only_a_failed_migrations_source_retries_a_taken_vm_id() {
        for (vm_id, retry_taken) in [(97, true), (98, false)] {
            let dir = TempDir::new().unwrap();
            let sock_path = dir.path().join("pylond.sock");
            let cfg = PylonConfig::parse(&format!(
                "park=vmm,socket={},vm_id={vm_id}",
                sock_path.display()
            ))
            .unwrap();
            let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
            state.on_vcpu_thread_start(0, || None);
            let listener = UnixListener::bind(&sock_path).unwrap();
            state.register();
            let session = accept_session(&listener);
            wait_until("the VM is managed", || state.is_managed());
            state.leave();
            drop(session);

            listener.set_nonblocking(false).unwrap();
            let server = serve_one_registration(
                listener,
                br#"{"accepted":false,"message":"a running VMM already registered this vm_id"}"#,
            );
            state.rejoin(retry_taken);
            let (_, _, listener) = server.join().unwrap();
            let refused_at = Instant::now();
            wait_until("the VM is unmanaged", || !state.is_managed());

            // Another file in the socket's directory doesn't bring the next try forward.
            fs::write(dir.path().join("other"), b"").unwrap();
            if retry_taken {
                let _session = accept_session(&listener);
                assert!(refused_at.elapsed() > Duration::from_secs(4));
                wait_until("the VM is managed again", || state.is_managed());
            } else {
                listener.set_nonblocking(true).unwrap();
                thread::sleep(Duration::from_secs(6));
                assert!(matches!(
                    listener.accept(),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock
                ));
                assert!(!state.is_managed());
            }
        }
    }

    #[cfg(all(feature = "kvm", target_arch = "x86_64"))]
    #[test]
    fn test_tsc_rates_match_within_kvms_tolerance() {
        assert!(tsc_rates_match(2_994_000, 2_994_000));
        // 250 ppm of 2.994 GHz is 748.5 kHz.
        assert!(tsc_rates_match(2_994_748, 2_994_000));
        assert!(tsc_rates_match(2_993_252, 2_994_000));
        assert!(!tsc_rates_match(2_994_749, 2_994_000));
        assert!(!tsc_rates_match(2_400_000, 2_994_000));
    }

    #[test]
    fn test_park_in_kvm_runs_without_a_core_once_its_bound_passes() {
        let state = running_vcpu0_state_parking_in_kvm();
        let slot0 = state.vcpu_slot(0).unwrap();
        let mut ops = Vec::new();
        let exit = |ops: &mut Vec<KvmParkOp>| {
            ops.clear();
            state.check_and_park_vcpu(
                0,
                || None,
                || false,
                |op| {
                    ops.push(op);
                    true
                },
            )
        };

        // A forced park starts the bound.
        request_park(&state, 0, 0);
        let bound = &state.park_bounds[0];
        assert!(exit(&mut ops));
        assert!(bound.is_armed());

        // Before it passes, an exit changes nothing.
        assert!(!exit(&mut ops));
        assert!(ops.is_empty());

        // Once it has passed, the next exit makes the vCPU runnable and stops the timer. The
        // vCPU stays parked: it has no core.
        thread::sleep(PARK_IN_KVM_BOUND * 2);
        assert!(bound.is_armed());
        assert!(!exit(&mut ops));
        assert_eq!(ops, [KvmParkOp::Run]);
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert!(!bound.is_armed());

        // The bound ends there: later exits leave the vCPU alone.
        thread::sleep(PARK_IN_KVM_BOUND * 2);
        assert!(!exit(&mut ops));
        assert!(ops.is_empty());

        // A core assignment ends the park as before.
        state.wake_vcpu(0).unwrap();
        assert!(exit(&mut ops));
        assert_eq!(ops, [KvmParkOp::Run]);
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
    }

    #[test]
    fn test_park_in_kvm_guest_park_request_after_forced_park_leaves_vcpu_parked() {
        let state = running_vcpu0_state_parking_in_kvm();
        let slot0 = state.vcpu_slot(0).unwrap();
        request_park(&state, 0, 0);
        assert!(state.check_and_park_vcpu(0, || None, || false, |_| true));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        let yields = slot0.yield_count.load(Ordering::Relaxed);

        // KVM woke the vCPU, and the guest's park thread asks to park: the doorbell's exit
        // finds the vCPU parked already, with no new park counted.
        slot0.state.store(VCPU_STATE_PARKING, Ordering::Release);
        assert!(!state.check_and_park_vcpu(0, || None, || false, |_| true));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert_eq!(slot0.yield_count.load(Ordering::Relaxed), yields);

        // A core assignment still ends the park.
        state.wake_vcpu(0).unwrap();
        assert!(state.check_and_park_vcpu(0, || None, || false, |_| true));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
    }

    #[test]
    fn test_park_in_kvm_boot_park_has_no_bound() {
        let state = running_vcpu0_state_parking_in_kvm();
        let slot0 = state.vcpu_slot(0).unwrap();
        state
            .host_slot(0)
            .unwrap()
            .park_on_boot
            .store(1, Ordering::Release);
        slot0.park_on_boot.store(1, Ordering::Release);
        report_heartbeat(&state);
        request_park(&state, 0, u64::MAX);
        assert!(state.check_and_park_vcpu(0, || None, || false, |_| true));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert!(!state.park_bounds[0].is_armed());

        thread::sleep(PARK_IN_KVM_BOUND * 2);
        let mut ops = Vec::new();
        assert!(!state.check_and_park_vcpu(
            0,
            || None,
            || false,
            |op| {
                ops.push(op);
                true
            }
        ));
        assert!(ops.is_empty());
    }

    #[test]
    fn test_park_in_kvm_waits_while_interrupts_are_off_or_halting_fails() {
        let state = running_vcpu0_state_parking_in_kvm();
        let slot0 = state.vcpu_slot(0).unwrap();
        request_park(&state, 0, 0);

        for refused in [KvmParkOp::InterruptsEnabled, KvmParkOp::Halt] {
            assert!(!state.check_and_park_vcpu(0, || None, || false, |op| op != refused));
            assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
            assert_eq!(slot0.revoke_requested.load(Ordering::Acquire), 1);
            assert_eq!(slot0.yield_count.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn test_revoke_within_grace_period_does_not_park() {
        let state = running_vcpu0_state();
        let slot0 = state.vcpu_slot(0).unwrap();

        // Without a revocation or a request from the guest, nothing happens.
        assert!(!state.check_and_park_vcpu(0, || None, || false, |_| false));

        // A revocation still inside its grace period leaves the vCPU running and the
        // request pending.
        request_park(&state, 0, u64::MAX);
        assert!(!state.check_and_park_vcpu(0, || None, || false, |_| false));
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        assert_eq!(slot0.revoke_requested.load(Ordering::Acquire), 1);
        assert_eq!(slot0.yield_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_cooperative_park_and_wake() {
        let state = running_vcpu0_state();
        let slot0 = state.vcpu_slot(0).unwrap();

        // The guest agrees to a pending revocation by writing VCPU_STATE_PARKING.
        request_park(&state, 0, u64::MAX);
        slot0.state.store(VCPU_STATE_PARKING, Ordering::Release);

        assert!(park_on_worker_and_wake(&state, 0));
        assert_eq!(slot0.yield_count.load(Ordering::Relaxed), 1);
        assert_eq!(slot0.forced_preempt_count.load(Ordering::Relaxed), 0);

        // A guest may also give a core back with no revocation pending.
        slot0.state.store(VCPU_STATE_PARKING, Ordering::Release);
        assert!(park_on_worker_and_wake(&state, 0));
        assert_eq!(slot0.yield_count.load(Ordering::Relaxed), 2);
        assert_eq!(slot0.forced_preempt_count.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_forced_park_after_deadline() {
        let state = running_vcpu0_state();
        let slot0 = state.vcpu_slot(0).unwrap();

        // A deadline of 0 has always passed.
        request_park(&state, 0, 0);

        assert!(park_on_worker_and_wake(&state, 0));
        assert_eq!(slot0.yield_count.load(Ordering::Relaxed), 1);
        assert_eq!(slot0.forced_preempt_count.load(Ordering::Relaxed), 1);
    }

    /// The guest can write its whole slot, but the revocation and its deadline come from the
    /// host page: clearing or postponing them there doesn't keep the vCPU running, and a
    /// `PARKED` it writes isn't published to `pylond`.
    #[test]
    fn test_forced_park_ignores_the_guest_copy_of_the_revocation() {
        let state = running_vcpu0_state();
        let slot0 = state.vcpu_slot(0).unwrap();
        let host0 = state.host_slot(0).unwrap();

        request_park(&state, 0, 0);
        slot0.revoke_requested.store(0, Ordering::Release);
        slot0.revoke_deadline_tsc.store(u64::MAX, Ordering::Relaxed);
        slot0.state.store(VCPU_STATE_PARKED, Ordering::Release);
        assert_eq!(host0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);

        slot0.state.store(VCPU_STATE_RUNNING, Ordering::Release);
        assert!(park_on_worker_and_wake(&state, 0));
        assert_eq!(host0.yield_count.load(Ordering::Relaxed), 1);
        assert_eq!(slot0.forced_preempt_count.load(Ordering::Relaxed), 1);
        assert_eq!(host0.revoke_requested.load(Ordering::Acquire), 0);
        assert_eq!(host0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
    }

    #[test]
    fn test_park_publishes_guest_timer_in_host_tsc() {
        let state = running_vcpu0_state();
        let slot0 = state.vcpu_slot(0).unwrap();

        // Without a measured offset, a guest timer can't be placed on the host's clock.
        slot0.state.store(VCPU_STATE_PARKING, Ordering::Release);
        assert_eq!(
            park_with_timer_on_worker_and_wake(&state, 0, Some(5_000)),
            (true, 0)
        );

        // The guest TSC started when the host TSC was at 1,000,000.
        slot0
            .guest_tsc_offset
            .store(0u64.wrapping_sub(1_000_000), Ordering::Release);
        slot0.state.store(VCPU_STATE_PARKING, Ordering::Release);
        assert_eq!(
            park_with_timer_on_worker_and_wake(&state, 0, Some(5_000)),
            (true, 1_005_000)
        );

        // No armed timer (the MSR reads 0), or the MSR couldn't be read.
        for guest_timer in [Some(0), None] {
            slot0.state.store(VCPU_STATE_PARKING, Ordering::Release);
            assert_eq!(
                park_with_timer_on_worker_and_wake(&state, 0, guest_timer),
                (true, 0)
            );
        }
    }

    #[test]
    fn test_measure_guest_tsc_offset() {
        assert_eq!(measure_guest_tsc_offset(|| None), None);

        // A guest TSC 12,345 cycles ahead of the host's.
        let offset = measure_guest_tsc_offset(|| Some(read_host_tsc() + 12_345)).unwrap();
        let error = offset.wrapping_sub(12_345) as i64;
        assert!(error.abs() < 10_000_000, "offset error {error} cycles");

        // A guest TSC that started at 0 when the host TSC was well past it.
        let offset = measure_guest_tsc_offset(|| Some(0)).unwrap();
        assert!((offset as i64) < 0);
    }

    #[test]
    fn test_vtimer_deadline_needs_enable_and_no_mask() {
        // ENABLE set, IMASK clear: the timer will fire at CVAL. ISTATUS (bit 2) doesn't matter.
        assert_eq!(vtimer_deadline(0b001, 777), 777);
        assert_eq!(vtimer_deadline(0b101, 777), 777);
        // Disabled, or masked: no interrupt will come, so nothing to publish.
        assert_eq!(vtimer_deadline(0b000, 777), 0);
        assert_eq!(vtimer_deadline(0b011, 777), 0);
        assert_eq!(vtimer_deadline(0b010, 777), 0);
        // The guest's compare value is 0 when the timer is armed for the epoch.
        assert_eq!(vtimer_deadline(0b001, 0), 0);
    }

    #[test]
    fn test_vtimer_awaits_rearm_only_when_fired_and_masked() {
        assert!(vtimer_awaits_rearm(0b111));
        // Armed, whether or not it is due: `vtimer_deadline` publishes it.
        assert!(!vtimer_awaits_rearm(0b001));
        assert!(!vtimer_awaits_rearm(0b101));
        // Masked before it fired, or disabled.
        assert!(!vtimer_awaits_rearm(0b011));
        assert!(!vtimer_awaits_rearm(0b110));
        assert!(!vtimer_awaits_rearm(0b000));
    }

    /// Accepts one registration on `listener`, answers it with `reply`, and returns the request,
    /// the number of FDs that came with it, and the listener.
    fn serve_one_registration(
        listener: UnixListener,
        reply: &'static [u8],
    ) -> thread::JoinHandle<(DaemonRegistrationPayload, usize, UnixListener)> {
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let mut iov = [libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            }];
            let mut fds = [0i32; 8];
            // SAFETY: `iov` points to a valid mutable stack buffer `buf` and `fds` has space for 8 FDs.
            let (bytes_read, fds_read) =
                unsafe { stream.recv_with_fds(&mut iov, &mut fds) }.unwrap();
            for &fd in &fds[..fds_read] {
                // SAFETY: Closing file descriptors received via SCM_RIGHTS in this test.
                unsafe {
                    libc::close(fd);
                }
            }
            let msg: DaemonRegistrationPayload =
                serde_json::from_slice(&buf[..bytes_read]).unwrap();
            (&stream).write_all(reply).unwrap();
            (msg, fds_read, listener)
        })
    }

    #[test]
    fn test_core_scheduling_refused_only_for_eperm() {
        assert!(refused_by_guard(&io::Error::from_raw_os_error(libc::EPERM)));
        assert!(!refused_by_guard(&io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!refused_by_guard(&io::Error::from_raw_os_error(
            libc::ENOMEM
        )));
    }

    #[test]
    fn test_daemon_socket_registration_scm_rights() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("pylond.sock");

        let server = serve_one_registration(
            UnixListener::bind(&sock_path).unwrap(),
            br#"{"accepted":true,"message":"ok"}"#,
        );

        let cfg = PylonConfig::parse(&format!(
            "park=vmm,socket={},vm_id=99,min_cores=1,max_cores=2,priority_weight=150",
            sock_path.display()
        ))
        .unwrap();

        // Creating the state doesn't register; `register` does.
        let state = PylonVmmState::new(&cfg, 2, 2).unwrap();
        state.set_managed();
        state.register();
        let (msg, fds_read, listener) = server.join().unwrap();
        assert_eq!(msg.vm_id, 99);
        assert_eq!(msg.num_vcpus, 2);
        assert_eq!(msg.min_cores, 1);
        assert_eq!(msg.max_cores, 2);
        assert_eq!(msg.priority_weight, 150);
        assert_eq!(msg.kick_signal, KICK_SIGNAL);
        assert!(!msg.wake_by_signal);
        // 1 shm_fd + 2 kick_eventfds + 2 wake_eventfds = 5 FDs
        assert_eq!(fds_read, 5);

        // A second call, as after a reboot in the same process, doesn't connect again.
        state.register();
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    /// `pylon-kick`'s irqfds become the kick `EventFd`s: kept for the next registration, and
    /// sent to `pylond` at once while it manages the VM, with one `EventFd` per vCPU that
    /// reaches the device's irqfd.
    #[test]
    fn replaced_kicks_go_to_pylond_while_it_manages_the_vm() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("pylond.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let cfg = PylonConfig::parse(&format!("park=vmm,socket={},vm_id=7", sock_path.display()))
            .unwrap();
        let state = PylonVmmState::new(&cfg, 2, 2).unwrap();
        let irqfds = || -> Vec<EventFd> {
            (0..2)
                .map(|_| EventFd::new(libc::EFD_NONBLOCK).unwrap())
                .collect()
        };

        // Unmanaged: kept, and nothing is sent.
        let first = irqfds();
        state.replace_kick_irqfds(first.iter().map(|fd| fd.try_clone().unwrap()).collect());
        state.kick_eventfd(1).unwrap().write(1).unwrap();
        assert_eq!(first[1].read().unwrap(), 1);
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        listener.set_nonblocking(false).unwrap();

        // Managed: sent to `pylond`.
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let mut iov = [libc::iovec {
                iov_base: buf.as_mut_ptr().cast(),
                iov_len: buf.len(),
            }];
            let mut fds = [0i32; 8];
            // SAFETY: `iov` points to `buf` and `fds` has room for 8 FDs.
            let (bytes_read, fds_read) =
                unsafe { stream.recv_with_fds(&mut iov, &mut fds) }.unwrap();
            let kicks: Vec<EventFd> = fds[..fds_read]
                .iter()
                // SAFETY: each FD came with the message, and nothing else owns it.
                .map(|&fd| unsafe { EventFd::from_raw_fd(fd) })
                .collect();
            let msg: serde_json::Value = serde_json::from_slice(&buf[..bytes_read]).unwrap();
            (&stream)
                .write_all(b"{\"accepted\":true,\"message\":\"kicks replaced\"}\n")
                .unwrap();
            (msg, kicks)
        });
        state.set_managed();
        let second = irqfds();
        state.replace_kick_irqfds(second.iter().map(|fd| fd.try_clone().unwrap()).collect());
        let (msg, kicks) = server.join().unwrap();
        assert_eq!(msg["action"], "kicks");
        assert_eq!(msg["vm_id"], 7);
        assert_eq!(kicks.len(), 2);
        kicks[1].write(1).unwrap();
        assert_eq!(second[1].read().unwrap(), 1);
        first[1].read().unwrap_err();

        // The next registration sends them too.
        let server = serve_one_registration(
            UnixListener::bind(dir.path().join("again.sock")).unwrap(),
            br#"{"accepted":true,"message":"ok"}"#,
        );
        state
            .register_with_daemon(&dir.path().join("again.sock"))
            .unwrap();
        let (_, fds_read, _) = server.join().unwrap();
        assert_eq!(fds_read, 5);
    }

    #[test]
    fn test_daemon_rejection_is_an_error() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("pylond.sock");

        let server = serve_one_registration(
            UnixListener::bind(&sock_path).unwrap(),
            br#"{"accepted":false,"message":"needs scx_pylon"}"#,
        );
        let cfg = PylonConfig::parse("park=kvm,vm_id=98").unwrap();
        let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
        state.set_managed();

        let err = state.register_with_daemon(&sock_path).unwrap_err();
        let (msg, _, _) = server.join().unwrap();
        assert!(msg.wake_by_signal);
        assert!(matches!(err, Error::DaemonRejected(m) if m == "needs scx_pylon"));
    }

    /// The guest counter read from a real vCPU converts to the host counter within a small
    /// error, and an unarmed virtual timer publishes no deadline.
    #[cfg(all(target_arch = "aarch64", feature = "kvm"))]
    #[test]
    fn test_real_kvm_vcpu_counter_offset_and_idle_timer() {
        use hypervisor::HypervisorVmConfig;

        let cfg = PylonConfig::parse("park=vmm,vm_id=44,initial_active_vcpus=1").unwrap();
        let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
        state.set_managed();

        let Ok(hv) = hypervisor::new() else {
            eprintln!("Skipping real KVM VM test because /dev/kvm is not accessible");
            return;
        };
        let vm = hv
            .create_vm(HypervisorVmConfig::default())
            .expect("failed to create KVM VM");
        let vcpu = vm
            .create_vcpu(0, None)
            .expect("failed to create KVM vCPU 0");
        let mut kvi = vcpu.create_vcpu_init();
        vm.get_preferred_target(&mut kvi).expect("preferred target");
        vcpu.vcpu_init(&kvi).expect("vcpu init");

        state.on_vcpu_thread_start(0, || read_guest_tsc(vcpu.as_ref()));

        let guest_now = read_guest_tsc(vcpu.as_ref()).expect("read guest counter");
        let host_now = read_host_tsc();
        let converted = state.shared_page().guest_to_host_tsc(guest_now);
        let error = host_now.wrapping_sub(converted) as i64;
        // Counter ticks (1 GHz on this class of hardware): a few ioctls' worth of error is fine,
        // a missing offset would be off by the VM's counter offset.
        assert!(
            error.abs() < 100_000_000,
            "converted guest counter off by {error} ticks"
        );
        assert_eq!(read_guest_tsc_deadline(vcpu.as_ref()), Some(0));
    }

    #[cfg(all(target_arch = "x86_64", feature = "kvm"))]
    #[test]
    fn test_e2e_real_kvm_vm_forced_park_on_kick_signal() {
        use hypervisor::{HypervisorVmConfig, VmExit};
        use vm_memory::{Bytes, GuestMemoryBackend};
        use vmm_sys_util::signal::register_signal_handler;

        use crate::GuestMemory;

        extern "C" fn handle_signal(_: i32, _: *mut libc::siginfo_t, _: *mut libc::c_void) {}

        let cfg = PylonConfig::parse("park=vmm,vm_id=43,initial_active_vcpus=1").unwrap();
        let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
        state.set_managed();

        let Ok(hv) = hypervisor::new() else {
            eprintln!("Skipping real KVM VM test because /dev/kvm is not accessible");
            return;
        };
        let vm = hv
            .create_vm(HypervisorVmConfig::default())
            .expect("failed to create KVM VM");

        let code_gpa = GuestAddress(0x1000);
        let guest_mem = GuestMemory::from_ranges(&[(code_gpa, 0x1000)]).unwrap();
        let guest_mem = guest_mem.memory();
        for (index, region) in guest_mem.iter().enumerate() {
            // SAFETY: `region` is a valid GuestRegion backed by anonymous memory.
            unsafe {
                vm.create_user_memory_region(
                    index as u32,
                    region.start_addr().raw_value(),
                    region.len().try_into().unwrap(),
                    region.as_ptr(),
                    false,
                    false,
                    MemoryVisibility::Shared,
                )
                .expect("failed to register guest code memory region");
            }
        }
        let _pylon_region = state
            .setup_gpa_mapping(0x8000, &vm, &test_memory_slots())
            .expect("failed to map Pylon shared page");

        // A guest that never agrees to park: `jmp $` at GPA 0x1000.
        guest_mem
            .write_slice(&[0xEB, 0xFE], code_gpa)
            .expect("failed to write guest code");

        let state_vcpu = Arc::clone(&state);
        let vcpu_thread = thread::spawn(move || {
            // As in `vmm/src/cpu.rs`: a no-op handler, so the signal only interrupts KVM_RUN.
            register_signal_handler(KICK_SIGNAL, handle_signal).unwrap();
            let mut vcpu = vm
                .create_vcpu(0, None, Default::default())
                .expect("failed to create KVM vCPU 0");
            let mut sregs = vcpu.get_sregs().expect("get_sregs");
            sregs.cs.base = 0;
            sregs.cs.selector = 0;
            vcpu.set_sregs(&sregs).expect("set_sregs");
            let mut regs = vcpu.get_regs().expect("get_regs");
            regs.set_rip(0x1000);
            regs.set_rflags(0x2);
            vcpu.set_regs(&regs).expect("set_regs");

            state_vcpu.on_vcpu_thread_start(0, || read_guest_tsc(vcpu.as_ref()));

            // The measured offset puts the guest's TSC on the host's clock. Unconverted, it
            // would be off by the host's uptime: KVM starts a new vCPU's TSC at 0.
            let guest_now = read_guest_tsc(vcpu.as_ref()).expect("read guest TSC");
            let host_now = read_host_tsc();
            let converted = state_vcpu.shared_page().guest_to_host_tsc(guest_now);
            let error = host_now.wrapping_sub(converted) as i64;
            assert!(
                error.abs() < 100_000_000,
                "converted guest TSC off by {error} cycles"
            );

            loop {
                // The kick signal makes KVM_RUN fail with EINTR, which the KVM backend
                // reports as `VmExit::Ignore`.
                match vcpu.run().expect("vcpu.run failed") {
                    VmExit::Ignore => {}
                    other => panic!("unexpected VM exit: {other:?}"),
                }
                if state_vcpu.check_and_park_vcpu(
                    0,
                    || read_guest_tsc_deadline(vcpu.as_ref()),
                    || false,
                    |_| false,
                ) {
                    break;
                }
            }
        });

        let slot0 = state.vcpu_slot(0).unwrap();
        for _ in 0..500 {
            if slot0.host_tid.load(Ordering::Acquire) != 0
                && slot0.state.load(Ordering::Acquire) == VCPU_STATE_RUNNING
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let tid = slot0.host_tid.load(Ordering::Acquire);
        assert_ne!(tid, 0);

        // Do what pylond does once a revocation's deadline has passed: the request is pending,
        // its deadline (0) is over, and the vCPU thread gets the kick signal. Resend it, as
        // pylond does, in case one lands while the thread is outside KVM_RUN.
        request_park(&state, 0, 0);
        for _ in 0..500 {
            if slot0.state.load(Ordering::Acquire) == VCPU_STATE_PARKED {
                break;
            }
            // SAFETY: `tgkill` signals thread `tid` of this process; the vCPU thread has a
            // handler installed for `KICK_SIGNAL`.
            unsafe {
                libc::syscall(
                    libc::SYS_tgkill,
                    libc::getpid(),
                    tid as libc::pid_t,
                    KICK_SIGNAL,
                );
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert_eq!(slot0.revoke_requested.load(Ordering::Acquire), 0);
        assert_eq!(slot0.forced_preempt_count.load(Ordering::Acquire), 1);
        assert_eq!(slot0.yield_count.load(Ordering::Acquire), 1);

        state.wake_vcpu(0).unwrap();
        vcpu_thread.join().expect("KVM vCPU thread panicked");
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
    }

    /// A real KVM VM with one vCPU whose guest spins (`b .`) and never agrees to park, so the
    /// vCPU thread parks only when `check_and_park_vcpu` says so. The thread runs until `stop`.
    #[cfg(all(target_arch = "aarch64", feature = "kvm"))]
    struct SpinGuest {
        state: Arc<PylonVmmState>,
        stop: Arc<AtomicBool>,
        thread: thread::JoinHandle<()>,
        tid: libc::pid_t,
        _pylon_region: Arc<GuestRegion>,
    }

    #[cfg(all(target_arch = "aarch64", feature = "kvm"))]
    impl SpinGuest {
        /// `None` if `/dev/kvm` isn't usable.
        fn start(vm_id: u64) -> Option<Self> {
            use hypervisor::{HypervisorVmConfig, VmExit};
            use vm_memory::{Bytes, GuestMemoryBackend};
            use vmm_sys_util::signal::register_signal_handler;

            use crate::GuestMemory;

            extern "C" fn handle_signal(_: i32, _: *mut libc::siginfo_t, _: *mut libc::c_void) {}

            let hv = hypervisor::new().ok()?;
            let cfg =
                PylonConfig::parse(&format!("park=vmm,vm_id={vm_id},initial_active_vcpus=1",))
                    .unwrap();
            let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
            state.set_managed();
            let vm = hv
                .create_vm(HypervisorVmConfig::default())
                .expect("failed to create KVM VM");

            // `b .`, the branch to itself, at the start of one page of guest memory.
            let code_gpa = GuestAddress(0x4000_0000);
            let guest_mem = GuestMemory::from_ranges(&[(code_gpa, 0x1000)]).unwrap();
            let guest_mem = guest_mem.memory();
            for (index, region) in guest_mem.iter().enumerate() {
                // SAFETY: `region` is a valid GuestRegion backed by anonymous memory, which
                // the vCPU thread keeps alive by owning `guest_mem`.
                unsafe {
                    vm.create_user_memory_region(
                        index as u32,
                        region.start_addr().raw_value(),
                        region.len().try_into().unwrap(),
                        region.as_ptr(),
                        false,
                        false,
                        MemoryVisibility::Shared,
                    )
                    .expect("failed to register guest code memory region");
                }
            }
            let pylon_region = state
                .setup_gpa_mapping(0x8000, &vm, &test_memory_slots())
                .expect("failed to map Pylon shared page");
            guest_mem
                .write_slice(&0x1400_0000u32.to_le_bytes(), code_gpa)
                .expect("failed to write guest code");

            let stop = Arc::new(AtomicBool::new(false));
            let (state_vcpu, stop_vcpu) = (Arc::clone(&state), Arc::clone(&stop));
            let thread = thread::spawn(move || {
                // As in `vmm/src/cpu.rs`: a no-op handler, so the signal only interrupts KVM_RUN.
                register_signal_handler(KICK_SIGNAL, handle_signal).unwrap();
                let _guest_mem = guest_mem;
                let mut vcpu = vm
                    .create_vcpu(0, None)
                    .expect("failed to create KVM vCPU 0");
                let mut kvi = vcpu.create_vcpu_init();
                vm.get_preferred_target(&mut kvi).expect("preferred target");
                vcpu.vcpu_init(&kvi).expect("vcpu init");
                vcpu.setup_regs(0, code_gpa.raw_value(), 0, false)
                    .expect("setup_regs");

                state_vcpu.on_vcpu_thread_start(0, || read_guest_tsc(vcpu.as_ref()));
                while !stop_vcpu.load(Ordering::Acquire) {
                    // The kick signal makes KVM_RUN fail with EINTR, which the KVM backend
                    // reports as `VmExit::Ignore`.
                    match vcpu.run().expect("vcpu.run failed") {
                        VmExit::Ignore => {}
                        other => panic!("unexpected VM exit: {other:?}"),
                    }
                    state_vcpu.check_and_park_vcpu(
                        0,
                        || read_guest_tsc_deadline(vcpu.as_ref()),
                        || false,
                        |_| false,
                    );
                }
            });

            let slot0 = state.vcpu_slot(0).unwrap();
            for _ in 0..500 {
                if slot0.host_tid.load(Ordering::Acquire) != 0
                    && slot0.state.load(Ordering::Acquire) == VCPU_STATE_RUNNING
                {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            let tid = slot0.host_tid.load(Ordering::Acquire) as libc::pid_t;
            assert_ne!(tid, 0);
            Some(Self {
                state,
                stop,
                thread,
                tid,
                _pylon_region: pylon_region,
            })
        }

        /// Sends the kick signal, as `pylond` does for a revocation.
        fn kick(&self) {
            // SAFETY: `tgkill` signals thread `tid` of this process; the vCPU thread has a
            // handler installed for `KICK_SIGNAL`.
            unsafe {
                libc::syscall(libc::SYS_tgkill, libc::getpid(), self.tid, KICK_SIGNAL);
            }
        }

        /// Requests a revocation whose grace period is over, as `pylond` does.
        fn request_forced_revocation(&self) {
            request_park(&self.state, 0, 0);
        }

        /// Stops the vCPU thread and waits for it.
        fn stop(self) {
            self.stop.store(true, Ordering::Release);
            // Kick it out of KVM_RUN, or wake it if it is parked.
            for _ in 0..500 {
                if self.thread.is_finished() {
                    break;
                }
                self.kick();
                let _ = self.state.wake_vcpu(0);
                thread::sleep(Duration::from_millis(2));
            }
            self.thread.join().expect("KVM vCPU thread panicked");
        }
    }

    /// An aarch64 guest that never agrees to park is parked by the kick signal once the grace
    /// period is over: the same path as the x86_64 test below, on a real aarch64 KVM vCPU.
    #[cfg(all(target_arch = "aarch64", feature = "kvm"))]
    #[test]
    fn test_e2e_real_kvm_vcpu_aarch64_forced_park_on_kick_signal() {
        let Some(guest) = SpinGuest::start(45) else {
            eprintln!("Skipping real KVM VM test because /dev/kvm is not accessible");
            return;
        };
        let slot0 = guest.state.vcpu_slot(0).unwrap();

        // Resend the signal, as pylond does, in case one lands while the thread is outside
        // KVM_RUN.
        guest.request_forced_revocation();
        for _ in 0..500 {
            if slot0.state.load(Ordering::Acquire) == VCPU_STATE_PARKED {
                break;
            }
            guest.kick();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert_eq!(slot0.revoke_requested.load(Ordering::Acquire), 0);
        assert_eq!(slot0.forced_preempt_count.load(Ordering::Acquire), 1);
        assert_eq!(slot0.yield_count.load(Ordering::Acquire), 1);

        guest.state.wake_vcpu(0).unwrap();
        for _ in 0..500 {
            if slot0.state.load(Ordering::Acquire) == VCPU_STATE_RUNNING {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
        guest.stop();
    }

    /// Latency of the forced-park path on a real aarch64 KVM vCPU: from the revocation request
    /// (and first kick signal) until `PARKED`, and from the wake to `RUNNING` again. Run with
    /// `cargo test -p vmm --features kvm --lib bench_forced_park -- --ignored --nocapture`.
    #[cfg(all(target_arch = "aarch64", feature = "kvm"))]
    #[test]
    #[ignore = "a benchmark: prints latencies"]
    fn bench_forced_park_latency_real_kvm_aarch64() {
        use core::hint::spin_loop;

        use pylon_abi::clock::architectural_counter_khz;

        const ITERATIONS: usize = 3000;
        // As pylond: re-send the kick this often (`REVOKE_RESIGNAL_US`).
        const RESIGNAL_US: u64 = 10;

        let Some(guest) = SpinGuest::start(46) else {
            eprintln!("Skipping real KVM VM test because /dev/kvm is not accessible");
            return;
        };
        let khz = architectural_counter_khz().expect("CNTFRQ_EL0 is set");
        let to_ns = |ticks: u64| ticks.saturating_mul(1_000_000) / khz;
        let resignal = RESIGNAL_US * khz / 1000;
        let slot0 = guest.state.vcpu_slot(0).unwrap();

        let (mut park_ns, mut wake_ns, mut resignals) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..ITERATIONS {
            let start = read_host_tsc();
            guest.request_forced_revocation();
            guest.kick();
            let (mut last_signal, mut signals) = (start, 1u32);
            while slot0.state.load(Ordering::Acquire) != VCPU_STATE_PARKED {
                let now = read_host_tsc();
                assert!(now - start < khz * 1000, "no park within 1 s");
                if now - last_signal >= resignal {
                    guest.kick();
                    last_signal = now;
                    signals += 1;
                }
                spin_loop();
            }
            park_ns.push(to_ns(read_host_tsc() - start));
            resignals.push(signals);

            // Let it settle in the park before waking, as a core handoff would.
            thread::sleep(Duration::from_micros(200));
            let wake_start = read_host_tsc();
            guest.state.wake_vcpu(0).unwrap();
            while slot0.state.load(Ordering::Acquire) != VCPU_STATE_RUNNING {
                assert!(
                    read_host_tsc() - wake_start < khz * 1000,
                    "no wake within 1 s"
                );
                spin_loop();
            }
            wake_ns.push(to_ns(read_host_tsc() - wake_start));
            // Let the vCPU get back into KVM_RUN.
            thread::sleep(Duration::from_micros(200));
        }
        guest.stop();

        let report = |name: &str, mut v: Vec<u64>| {
            v.sort_unstable();
            let mean = v.iter().sum::<u64>() as f64 / v.len() as f64 / 1000.0;
            let at = |q: usize| v[(v.len() * q / 100).min(v.len() - 1)] as f64 / 1000.0;
            eprintln!(
                "{name}: n={} mean={mean:.1} us p50={:.1} p90={:.1} p99={:.1} max={:.1}",
                v.len(),
                at(50),
                at(90),
                at(99),
                *v.last().unwrap() as f64 / 1000.0
            );
        };
        report("forced park (request -> PARKED)", park_ns);
        report("wake (wake_vcpu -> RUNNING)     ", wake_ns);
        let quick = resignals.iter().filter(|&&n| n == 1).count();
        eprintln!(
            "parked within {RESIGNAL_US} us, before any re-signal: {quick}/{ITERATIONS}; \
             most signals sent for one park: {}",
            resignals.iter().max().unwrap()
        );
    }

    #[cfg(all(target_arch = "x86_64", feature = "kvm"))]
    #[test]
    fn test_e2e_real_kvm_vm_pylon_shared_gpa_and_cooperative_park() {
        use hypervisor::{HypervisorVmConfig, VmExit};
        use vm_memory::{Bytes, GuestMemoryBackend};

        use crate::GuestMemory;

        // Map Pylon shared page at GPA 0x8000 so 16-bit real-mode guest code can address it directly.
        let cfg = PylonConfig::parse("park=vmm,vm_id=42,initial_active_vcpus=1").unwrap();
        let state = PylonVmmState::new(&cfg, 1, 1).unwrap();
        state.set_managed();

        let Ok(hv) = hypervisor::new() else {
            eprintln!("Skipping real KVM VM test because /dev/kvm is not accessible");
            return;
        };
        let vm = hv
            .create_vm(HypervisorVmConfig::default())
            .expect("failed to create KVM VM");

        let code_gpa = GuestAddress(0x1000);
        let guest_mem = GuestMemory::from_ranges(&[(code_gpa, 0x2000)]).unwrap();
        let guest_mem = guest_mem.memory();
        for (index, region) in guest_mem.iter().enumerate() {
            // SAFETY: `region` is a valid GuestRegion backed by anonymous memory.
            unsafe {
                vm.create_user_memory_region(
                    index as u32,
                    region.start_addr().raw_value(),
                    region.len().try_into().unwrap(),
                    region.as_ptr(),
                    false,
                    false,
                    MemoryVisibility::Shared,
                )
                .expect("failed to register guest code memory region");
            }
        }

        let pylon_region = state
            .setup_gpa_mapping(0x8000, &vm, &test_memory_slots())
            .expect("failed to map Pylon shared page into KVM guest GPA 0x8000");
        assert_eq!(pylon_region.slot(), Some(1));
        // The page has a memory slot of its own and stays out of guest RAM (K4).
        assert!(guest_mem.find_region(GuestAddress(0x8000)).is_none());

        // 16-bit x86 guest code at GPA 0x1000 interacting with PylonSharedPage at GPA 0x8000:
        // - 0x8000: PylonHeader.magic (low 16 bits == 0x4D31, "1M")
        // - 0x8040: PylonTelemetry.runnable_threads (u32)
        // - 0x8060: PylonTelemetry.guest_heartbeat (u64)
        // - 0x8080: PylonVcpuSlot[0].state (u8, offset 128 = 0x80)
        // - 0x80A0: PylonVcpuSlot[0].revoke_requested (u8, offset 128 + 32 = 160 = 0xA0)
        // Without an in-kernel irqchip, HLT exits to userspace; here it stands in for the
        // park doorbell of spec/06-guest-kick-path.md §4.3.
        let guest_code: [u8; 37] = [
            0xA1, 0x00, 0x80, // mov ax, [0x8000]
            0xC7, 0x06, 0x40, 0x80, 0x03, 0x00, // mov word ptr [0x8040], 3
            // loop (0x1009):
            0xFF, 0x06, 0x60, 0x80, // inc word ptr [0x8060]
            0x80, 0x3E, 0xA0, 0x80, 0x01, // cmp byte ptr [0x80A0], 1
            0x75, 0xF5, // jne 0x1009
            0xC6, 0x06, 0x80, 0x80, 0x02, // mov byte ptr [0x8080], 2 (VCPU_STATE_PARKING)
            0xF4, // hlt (1st exit -> VMM parks cooperatively)
            // after wakeup (0x101A):
            0xFF, 0x06, 0x60, 0x80, // inc word ptr [0x8060]
            0xC7, 0x06, 0x40, 0x80, 0x07, 0x00, // mov word ptr [0x8040], 7
            0xF4, // hlt (2nd exit -> test complete)
        ];
        guest_mem
            .write_slice(&guest_code, code_gpa)
            .expect("failed to write guest code");

        let state_vcpu = Arc::clone(&state);
        let vcpu_thread = thread::spawn(move || {
            let mut vcpu = vm
                .create_vcpu(0, None, Default::default())
                .expect("failed to create KVM vCPU 0");

            let mut sregs = vcpu.get_sregs().expect("get_sregs");
            sregs.cs.base = 0;
            sregs.cs.selector = 0;
            sregs.ds.base = 0;
            sregs.ds.selector = 0;
            vcpu.set_sregs(&sregs).expect("set_sregs");

            let mut regs = vcpu.get_regs().expect("get_regs");
            regs.set_rip(0x1000);
            regs.set_rflags(0x2);
            vcpu.set_regs(&regs).expect("set_regs");

            state_vcpu.on_vcpu_thread_start(0, || read_guest_tsc(vcpu.as_ref()));

            // First KVM_RUN: guest updates telemetry and spins until host sets revoke_requested = 1,
            // then agrees with VCPU_STATE_PARKING and executes HLT.
            match vcpu.run().expect("1st vcpu.run failed") {
                VmExit::Reset | VmExit::Ignore => {}
                other => panic!("unexpected 1st VM exit: {other:?}"),
            }

            // Post-exit hook: sees VCPU_STATE_PARKING, parks in VCPU_STATE_PARKED until woken via wake_eventfd.
            assert!(state_vcpu.check_and_park_vcpu(
                0,
                || read_guest_tsc_deadline(vcpu.as_ref()),
                || false,
                |_| false
            ));

            // Second KVM_RUN after host wakeup: guest writes runnable_threads = 7 and executes final HLT.
            match vcpu.run().expect("2nd vcpu.run failed") {
                VmExit::Reset | VmExit::Ignore => {}
                other => panic!("unexpected 2nd VM exit: {other:?}"),
            }

            vcpu.get_regs().expect("get_regs after 2nd run").get_rax()
        });

        let page = state.shared_page();
        let slot0 = state.vcpu_slot(0).unwrap();

        // 1. Wait for the KVM guest to write runnable_threads = 3 and increment guest_heartbeat via GPA 0x8000.
        for _ in 0..200 {
            if page.telemetry.runnable_threads.load(Ordering::Acquire) == 3
                && page.telemetry.guest_heartbeat.load(Ordering::Acquire) > 0
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(page.telemetry.runnable_threads.load(Ordering::Acquire), 3);
        assert!(page.telemetry.guest_heartbeat.load(Ordering::Acquire) > 0);
        assert_ne!(slot0.host_tid.load(Ordering::Acquire), 0);

        // 2. Request a revocation with a deadline that never passes, so only the guest's consent can
        //    park the vCPU: the guest sees [0x80A0] == 1, writes PARKING, executes HLT, and the VMM parks vCPU 0.
        request_park(&state, 0, u64::MAX);

        for _ in 0..200 {
            if slot0.state.load(Ordering::Acquire) == VCPU_STATE_PARKED {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_PARKED);
        assert_eq!(slot0.revoke_requested.load(Ordering::Acquire), 0);
        assert_eq!(slot0.yield_count.load(Ordering::Acquire), 1);
        assert_eq!(slot0.forced_preempt_count.load(Ordering::Acquire), 0);
        assert_ne!(slot0.guest_tsc_offset.load(Ordering::Acquire), 0);
        // No in-kernel local APIC here, so there's no TSC-deadline timer to publish.
        assert_eq!(slot0.park_timer_deadline_tsc.load(Ordering::Acquire), 0);

        // 3. Wake the parked KVM vCPU thread via wake_eventfd and verify it resumes KVM execution.
        state.wake_vcpu(0).unwrap();
        let guest_rax = vcpu_thread.join().expect("KVM vCPU thread panicked");

        // Verify the guest read PylonHeader.magic[0..2] (0x4D31) from GPA 0x8000 and updated runnable_threads = 7.
        assert_eq!(guest_rax & 0xFFFF, 0x4D31);
        assert_eq!(page.telemetry.runnable_threads.load(Ordering::Acquire), 7);
        assert_eq!(slot0.state.load(Ordering::Acquire), VCPU_STATE_RUNNING);
    }
}
