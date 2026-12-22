// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

use std::collections::HashMap;
use std::fs;
use std::future::Future;
use std::io::{self, Read, Write};
use std::mem::{size_of, size_of_val, zeroed};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{PermissionsExt, chown};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::ptr::{copy_nonoverlapping, null_mut};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use log::{info, warn};
use pylon_abi::{MAX_VCPUS, PCPU_UNASSIGNED, VCPU_STATE_PARKED};
use tokio::io::Interest;
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant, MissedTickBehavior, interval, sleep, timeout};

use crate::{
    EngineCounters, Error, KICKS_ACTION, LATENCY_BUCKETS_US, LatencyHistogram, MAX_VM_SLOTS,
    VM_SLOT_NONE, VcpuThread, VmHandle, VmKicksRequest, VmKicksResponse, VmPolicyUpdateRequest,
    VmPolicyUpdateResponse, VmRegistrationRequest, VmRegistrationResponse, VmSnapshot, VmStats,
    VmStatsRequest, VmStatsResponse, WakeReason, create_eventfd, pin_current_thread_to_core,
};

/// Maximum number of file descriptors passed in a single `SCM_RIGHTS` registration message
/// (`1` shared memory fd + `MAX_VCPUS` kick irqfds + `MAX_VCPUS` wake eventfds = 129).
pub const MAX_REGISTRATION_FDS: usize = 1 + 2 * MAX_VCPUS;

/// Maximum JSON payload size for a `VmRegistrationRequest`.
const MAX_PAYLOAD_BYTES: usize = 4096;

/// Connections each listener (the control socket, the metrics server) serves at once. Further
/// ones are closed at once, so idle clients can't use up `pylond`'s file descriptors.
pub const MAX_CONNECTIONS: usize = 64;

/// How long a connection may take to send its request and receive the response.
pub const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause after a failed `accept`, such as `EMFILE`, before accepting again.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// How often a listener warns that it is turning connections away.
const FULL_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Admits connections to one listener: at most `MAX_CONNECTIONS` at a time, each for at most
/// `CONNECTION_TIMEOUT`.
struct ConnectionLimit {
    name: &'static str,
    permits: Arc<Semaphore>,
    timeout: Duration,
    last_full_warn: Option<Instant>,
}

impl ConnectionLimit {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            permits: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            timeout: CONNECTION_TIMEOUT,
            last_full_warn: None,
        }
    }

    /// A permit for a new connection, or `None` if `MAX_CONNECTIONS` are open; the caller then
    /// drops the connection.
    fn admit(&mut self) -> Option<OwnedSemaphorePermit> {
        let permit = Arc::clone(&self.permits).try_acquire_owned().ok();
        if permit.is_none()
            && self
                .last_full_warn
                .is_none_or(|last| last.elapsed() >= FULL_WARN_INTERVAL)
        {
            warn!(
                "{}: {MAX_CONNECTIONS} connections open; closing new ones",
                self.name
            );
            self.last_full_warn = Some(Instant::now());
        }
        permit
    }

    /// Runs `conn` with `permit`, ending it after `CONNECTION_TIMEOUT`.
    fn spawn<F>(&self, permit: OwnedSemaphorePermit, conn: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let name = self.name;
        let limit = self.timeout;
        tokio::spawn(async move {
            let _permit = permit;
            if timeout(limit, conn).await.is_err() {
                warn!("{name}: closed a connection idle for {limit:?}");
            }
        })
    }

    /// Logs a failed `accept` and waits before the next one. Running out of file descriptors
    /// (`EMFILE`, `ENFILE`) or a connection aborted before it was accepted doesn't stop
    /// `pylond`.
    async fn accept_failed(&self, err: &io::Error) {
        warn!("{}: accept failed: {err}", self.name);
        sleep(ACCEPT_ERROR_BACKOFF).await;
    }
}

/// Plane 1: Control Plane Unix domain socket server.
///
/// Runs on Host Core 0, accepts incoming VM registrations with `SCM_RIGHTS` file descriptors,
/// memory-maps each VM's `PylonSharedPage`, and publishes immutable `Arc<Vec<VmHandle>>`
/// snapshots to Plane 2 via `ArcSwap`.
pub struct ControlPlane {
    socket_path: PathBuf,
    vm_snapshot: Arc<VmSnapshot>,
    socket_mode: Option<u32>,
    socket_gid: Option<u32>,
    vcpu_domains: Option<Box<dyn VcpuDomainTable>>,
}

/// Where Plane 1 lists registered VMs' vCPU threads with their VMM's PID: `scx_pylon`'s
/// `pylon_vcpu_dom` map, which makes `scx_pylon` keep a listed thread's SMT siblings apart
/// before the thread ever owns a pCPU.
pub trait VcpuDomainTable: Send + Sync {
    /// Lists thread `tid` as the vCPU `thread`.
    fn insert(&self, tid: u32, thread: VcpuThread) -> scx_pylon::Result<()>;
    /// Removes thread `tid`.
    fn remove(&self, tid: u32) -> scx_pylon::Result<()>;
}

impl VcpuDomainTable for scx_pylon::VcpuDomainMap {
    fn insert(&self, tid: u32, thread: VcpuThread) -> scx_pylon::Result<()> {
        scx_pylon::VcpuDomainMap::insert(self, tid, thread.pid, thread.vm_slot, thread.vcpu)
    }

    fn remove(&self, tid: u32) -> scx_pylon::Result<()> {
        scx_pylon::VcpuDomainMap::remove(self, tid)
    }
}

/// Brings `table` in line with `current`, the vCPU threads of the registered VMs by thread
/// ID. `listed` holds what the table holds, so only changes are written. A thread that fails
/// to be listed is tried again next time.
pub fn sync_vcpu_domains(
    table: &dyn VcpuDomainTable,
    listed: &mut HashMap<u32, VcpuThread>,
    current: HashMap<u32, VcpuThread>,
) {
    listed.retain(|tid, thread| {
        if current.get(tid) == Some(thread) {
            return true;
        }
        if let Err(err) = table.remove(*tid) {
            warn!("Failed to remove vCPU thread {tid} from scx_pylon: {err}");
        }
        false
    });
    for (tid, thread) in current {
        if listed.contains_key(&tid) {
            continue;
        }
        match table.insert(tid, thread) {
            Ok(()) => {
                listed.insert(tid, thread);
            }
            Err(err) => warn!("Failed to list vCPU thread {tid} in scx_pylon: {err}"),
        }
    }
}

/// How often Plane 1 looks for VMs whose VMM has exited.
const VM_PRUNE_INTERVAL: Duration = Duration::from_secs(1);

impl ControlPlane {
    /// Creates a new `ControlPlane` bound to `socket_path` and updating `vm_snapshot`.
    pub fn new(socket_path: impl Into<PathBuf>, vm_snapshot: Arc<VmSnapshot>) -> Self {
        Self {
            socket_path: socket_path.into(),
            vm_snapshot,
            socket_mode: None,
            socket_gid: None,
            vcpu_domains: None,
        }
    }

    /// Lists registered VMs' vCPU threads in `table`, so `scx_pylon` isolates them from the
    /// start. The list is brought up to date once a second.
    #[must_use]
    pub fn with_vcpu_domains(mut self, table: impl VcpuDomainTable + 'static) -> Self {
        self.vcpu_domains = Some(Box::new(table));
        self
    }

    /// Sets the socket's permission bits and group once it is created. Without them, the
    /// socket keeps the process umask and group, which root's umask makes unwritable for
    /// non-root VMMs.
    #[must_use]
    pub fn with_socket_permissions(mut self, mode: Option<u32>, gid: Option<u32>) -> Self {
        self.socket_mode = mode;
        self.socket_gid = gid;
        self
    }

    /// Returns a reference to the shared `VmSnapshot` (`ArcSwap<Vec<VmHandle>>`).
    pub fn vm_snapshot(&self) -> &Arc<VmSnapshot> {
        &self.vm_snapshot
    }

    /// Pins the calling thread to Host Core 0 and runs the asynchronous registration server
    /// until `shutdown_rx` signals `true`.
    pub async fn run(&self, mut shutdown_rx: watch::Receiver<bool>) -> Result<(), Error> {
        if let Err(err) = pin_current_thread_to_core(0) {
            warn!("Plane 1 could not pin to Core 0: {err}");
        }

        if let Some(parent) = self.socket_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(Error::Io)?;
        }
        if self.socket_path.exists() {
            fs::remove_file(&self.socket_path).map_err(Error::Io)?;
        }

        // Bind under a temporary name and rename the socket into place once it listens and has
        // its group and mode: a client that finds the path can then connect. A VMM that found
        // it between bind() and listen() was refused, and doesn't retry.
        let bind_path = temporary_socket_path(&self.socket_path);
        if bind_path.exists() {
            fs::remove_file(&bind_path).map_err(Error::Io)?;
        }
        let listener = UnixListener::bind(&bind_path).map_err(Error::Io)?;
        if let Some(gid) = self.socket_gid {
            chown(&bind_path, None, Some(gid)).map_err(Error::Io)?;
        }
        if let Some(mode) = self.socket_mode {
            fs::set_permissions(&bind_path, fs::Permissions::from_mode(mode)).map_err(Error::Io)?;
        }
        fs::rename(&bind_path, &self.socket_path).map_err(Error::Io)?;
        info!(
            "Plane 1 (Control) listening on {}",
            self.socket_path.display()
        );

        let mut prune = interval(VM_PRUNE_INTERVAL);
        prune.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut listed_vcpus = HashMap::new();
        let mut limit = ConnectionLimit::new("Control socket");
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = prune.tick() => {
                    Self::remove_exited_vms(&self.vm_snapshot);
                    for vm in self.vm_snapshot.load().iter() {
                        let asked = vm.park_booted_vcpus();
                        if asked > 0 {
                            info!("VM {}: asked {asked} booted vCPU(s) to park", vm.vm_id());
                        }
                    }
                    if let Some(table) = &self.vcpu_domains {
                        let current = self
                            .vm_snapshot
                            .load()
                            .iter()
                            .flat_map(VmHandle::vcpu_threads)
                            .collect();
                        sync_vcpu_domains(table.as_ref(), &mut listed_vcpus, current);
                    }
                }
                accept_res = listener.accept() => {
                    let stream = match accept_res {
                        Ok((stream, _)) => stream,
                        Err(err) => {
                            limit.accept_failed(&err).await;
                            continue;
                        }
                    };
                    let Some(permit) = limit.admit() else {
                        continue;
                    };
                    let snapshot = Arc::clone(&self.vm_snapshot);
                    // The vCPU domain table is `scx_pylon`'s, so it is set exactly when
                    // `scx_pylon` is attached.
                    let scx_attached = self.vcpu_domains.is_some();
                    limit.spawn(permit, async move {
                        if let Err(err) =
                            handle_client_connection(stream, snapshot, scx_attached).await
                        {
                            warn!("Failed to handle VM registration client: {err}");
                        }
                    });
                }
            }
        }

        let _ = fs::remove_file(&self.socket_path);
        Ok(())
    }

    /// Removes VMs whose VMM process has exited, or whose `eventfd` writes block. Plane 2 then frees their cores. Returns the
    /// number removed.
    pub fn remove_exited_vms(vm_snapshot: &VmSnapshot) -> usize {
        let current = vm_snapshot.load();
        let (exited, alive): (Vec<VmHandle>, Vec<VmHandle>) = current
            .iter()
            .cloned()
            .partition(|vm| vm.vmm_exited() == Some(true) || vm.is_faulty() || vm.session_closed());
        for vm in &exited {
            if vm.is_faulty() {
                warn!(
                    "A write to an eventfd of VM {} blocked; removed its registration",
                    vm.vm_id()
                );
            } else if vm.vmm_exited() == Some(true) {
                info!("VMM of VM {} exited; removed its registration", vm.vm_id());
            } else {
                info!(
                    "VMM of VM {} closed its session; removed its registration",
                    vm.vm_id()
                );
            }
        }
        if !exited.is_empty() {
            vm_snapshot.store(Arc::new(alive));
        }
        exited.len()
    }

    /// Registers a `VmHandle` directly into the `ArcSwap` snapshot, replacing any existing entry
    /// with the same `vm_id`.
    pub fn publish_vm_handle(vm_snapshot: &VmSnapshot, handle: VmHandle) {
        let current = vm_snapshot.load();
        let mut next: Vec<VmHandle> = current
            .iter()
            .filter(|existing| existing.vm_id() != handle.vm_id())
            .cloned()
            .collect();
        // The lowest VM slot no other registered VM holds (spec 08 §4.3).
        let free_slot =
            (0..MAX_VM_SLOTS as u16).find(|slot| next.iter().all(|vm| vm.vm_slot() != *slot));
        handle.set_vm_slot(free_slot.unwrap_or(VM_SLOT_NONE));
        next.push(handle);
        vm_snapshot.store(Arc::new(next));
    }
}

/// Handles one client of the control socket. A VM that parks vCPUs inside KVM
/// (`wake_by_signal`) registers only while `scx_attached`: without `scx_pylon`, its woken vCPUs
/// would run on any CPU, including cores other VMs own (`spec/08-park-in-kvm.md` §4.3).
async fn handle_client_connection(
    stream: UnixStream,
    vm_snapshot: Arc<VmSnapshot>,
    scx_attached: bool,
) -> Result<(), Error> {
    let (payload, mut fds) = recv_msg_with_fds_async(&stream).await?;
    let peer = stream.peer_cred().ok();
    let peer_uid = peer.map(|cred| cred.uid());

    if fds.is_empty() {
        if let Ok(stats_req) = serde_json::from_slice::<VmStatsRequest>(&payload)
            && (stats_req.action.as_deref() == Some("stats")
                || stats_req.action.as_deref() == Some("metrics")
                || stats_req.action.as_deref() == Some("status"))
        {
            let snapshot = vm_snapshot.load();
            let mut vms_stats = Vec::new();
            for vm in snapshot.iter() {
                if let Some(target_id) = stats_req.vm_id
                    && vm.vm_id() != target_id
                {
                    continue;
                }
                // Each user sees only the VMs it registered.
                if !vm.is_managed_by(peer_uid) {
                    continue;
                }
                let page = vm.host_page();
                let mut current_cores = 0u32;
                let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
                for vcpu_slot in page.vcpus.iter().take(num_vcpus) {
                    if vcpu_slot.assigned_pcpu.load(Ordering::Acquire) != PCPU_UNASSIGNED
                        && vcpu_slot.state.load(Ordering::Acquire) != VCPU_STATE_PARKED
                    {
                        current_cores += 1;
                    }
                }
                vms_stats.push(VmStats {
                    vm_id: vm.vm_id(),
                    num_vcpus: vm.num_vcpus(),
                    min_cores: vm.min_cores(),
                    max_cores: vm.max_cores(),
                    priority_weight: vm.priority_weight(),
                    current_cores,
                    allocated_core_microseconds: vm.allocated_core_usec(),
                    cooperative_yields: vm.cooperative_yield_count(),
                    forced_preemptions: vm.forced_preempt_count(),
                    runnable_threads: vm
                        .shared_page()
                        .telemetry
                        .runnable_threads
                        .load(Ordering::Acquire),
                    handoffs_without_park: vm.handoff_without_park_count(),
                    woken_shared_microseconds: vm.woken_shared_usec(),
                    woken_unowned_microseconds: vm.woken_unowned_usec(),
                });
            }
            let resp = VmStatsResponse {
                accepted: true,
                message: "stats retrieved".to_owned(),
                vms: vms_stats,
            };
            return send_json_response_async(&stream, &resp).await;
        }

        match serde_json::from_slice::<VmPolicyUpdateRequest>(&payload) {
            Ok(req) => {
                let snapshot = vm_snapshot.load();
                let resp = if let Some(vm) = snapshot
                    .iter()
                    .find(|v| v.vm_id() == req.vm_id && v.is_managed_by(peer_uid))
                {
                    match vm.update_policy(req.min_cores, req.max_cores, req.priority_weight) {
                        Ok((min, max, weight)) => {
                            info!(
                                "Updated policy for VM {} (min_cores={}, max_cores={}, weight={})",
                                req.vm_id, min, max, weight
                            );
                            VmPolicyUpdateResponse {
                                accepted: true,
                                message: "policy updated".to_owned(),
                                min_cores: Some(min),
                                max_cores: Some(max),
                                priority_weight: Some(weight),
                            }
                        }
                        Err(err) => VmPolicyUpdateResponse {
                            accepted: false,
                            message: err.to_string(),
                            min_cores: None,
                            max_cores: None,
                            priority_weight: None,
                        },
                    }
                } else {
                    VmPolicyUpdateResponse {
                        accepted: false,
                        // The same answer for another user's VM, so its existence doesn't leak.
                        message: format!(
                            "VM {} not found, or registered by another user",
                            req.vm_id
                        ),
                        min_cores: None,
                        max_cores: None,
                        priority_weight: None,
                    }
                };
                send_json_response_async(&stream, &resp).await
            }
            Err(err) => {
                let resp = VmPolicyUpdateResponse {
                    accepted: false,
                    message: format!("invalid control request: {err}"),
                    min_cores: None,
                    max_cores: None,
                    priority_weight: None,
                };
                send_json_response_async(&stream, &resp).await
            }
        }
    } else if let Ok(req) = serde_json::from_slice::<VmKicksRequest>(&payload)
        && req.action == KICKS_ACTION
    {
        // Only the process that registered the VM may point its kicks elsewhere.
        let peer_pid = peer.and_then(|cred| cred.pid());
        let snapshot = vm_snapshot.load();
        let vm = snapshot.iter().find(|vm| {
            vm.vm_id() == req.vm_id
                && vm.is_managed_by(peer_uid)
                && peer_pid.is_some_and(|pid| vm.is_registered_by(pid))
        });
        let resp = match vm.map(|vm| vm.replace_kick_irqfds(fds)) {
            Some(Ok(())) => {
                info!("Replaced the kick irqfds of VM {}", req.vm_id);
                VmKicksResponse {
                    accepted: true,
                    message: "kicks replaced".to_owned(),
                }
            }
            Some(Err(err)) => {
                warn!("Refused new kick irqfds for VM {}: {err}", req.vm_id);
                VmKicksResponse {
                    accepted: false,
                    message: err.to_string(),
                }
            }
            None => VmKicksResponse {
                accepted: false,
                // The same answer for another process's VM, so its existence doesn't leak.
                message: format!(
                    "VM {} not found, or registered by another process",
                    req.vm_id
                ),
            },
        };
        send_json_response_async(&stream, &resp).await
    } else {
        let req: VmRegistrationRequest = serde_json::from_slice(&payload).map_err(Error::Json)?;
        let expected_vcpus = req.num_vcpus as usize;
        let expected_fds = 1 + 2 * expected_vcpus;
        let mut reply_doorbell: Option<OwnedFd> = None;
        let response = if fds.len() == expected_fds {
            let shm_fd = fds.remove(0);
            let wake_eventfds = fds.split_off(expected_vcpus);
            let kick_irqfds = fds;

            // `pylond` signals the registering VMM's vCPU threads when a revocation's deadline
            // passes, so bind the VM to the process at the other end of this socket.
            let peer_pid = peer.and_then(|cred| cred.pid());
            let handle = VmHandle::new(&req, shm_fd, kick_irqfds, wake_eventfds)
                .and_then(|handle| match peer_pid {
                    Some(pid) if pid > 0 => handle.with_vmm_pid(pid),
                    _ => Ok(handle),
                })
                .and_then(|handle| match peer_uid {
                    Some(uid) => handle.with_owner_uid(uid),
                    None => Ok(handle),
                })
                .and_then(|handle| {
                    // `pylond` makes the engine doorbell and sends it with its reply
                    // (`spec/11-adaptive-engine.md` §3.5): a VMM that doesn't take it never
                    // rings, and one registering with an older `pylond` gets none.
                    let doorbell = create_eventfd()?;
                    reply_doorbell = Some(doorbell.try_clone().map_err(Error::Io)?);
                    handle.with_engine_doorbell(doorbell)
                })
                .and_then(|handle| {
                    if !req.session {
                        return Ok(handle);
                    }
                    let session = stream.as_fd().try_clone_to_owned().map_err(Error::Io)?;
                    handle.with_session(session)
                });
            // A `vm_id` stays taken while the VMM that registered it runs and keeps its session
            // open: replacing it would leave that VM unmanaged. A VMM that closed its session,
            // such as the source of a live migration, has let it go, before the next prune
            // removes it (`spec/13-live-migration.md` §3.4). Plane 1 runs on one thread, and
            // nothing below awaits, so this check and the publish can't interleave with another
            // registration.
            let taken = vm_snapshot.load().iter().any(|vm| {
                vm.vm_id() == req.vm_id && vm.vmm_exited() != Some(true) && !vm.session_closed()
            });
            let handle = if taken {
                Err(Error::InvalidRegistration {
                    vm_id: req.vm_id,
                    reason: "a running VMM already registered this vm_id".to_owned(),
                })
            } else if req.wake_by_signal && !scx_attached {
                Err(Error::InvalidRegistration {
                    vm_id: req.vm_id,
                    reason: "it parks vCPUs inside KVM, which needs scx_pylon; \
                             start the VM with --pylon park=vmm or pylond with scx_pylon"
                        .to_owned(),
                })
            } else {
                handle
            };
            match handle {
                Ok(handle) => {
                    info!(
                        "Registered VM {} (vcpus={}, min_cores={}, max_cores={}, weight={})",
                        req.vm_id, req.num_vcpus, req.min_cores, req.max_cores, req.priority_weight
                    );
                    ControlPlane::publish_vm_handle(&vm_snapshot, handle);
                    VmRegistrationResponse {
                        accepted: true,
                        message: "registered".to_owned(),
                        session: req.session,
                    }
                }
                Err(err) => {
                    // Logged here too, for operators who read only pylond's log.
                    warn!("Rejected registration of VM {}: {err}", req.vm_id);
                    VmRegistrationResponse {
                        accepted: false,
                        message: err.to_string(),
                        session: false,
                    }
                }
            }
        } else {
            let message = format!("expected {expected_fds} FDs, got {}", fds.len());
            warn!("Rejected registration of VM {}: {message}", req.vm_id);
            VmRegistrationResponse {
                accepted: false,
                message,
                session: false,
            }
        };

        let doorbell = reply_doorbell
            .as_ref()
            .filter(|_| response.accepted)
            .map(AsFd::as_fd);
        match send_json_response_with_fd_async(&stream, &response, doorbell).await {
            // A VMM that gave up waiting has closed the socket.
            Err(Error::Io(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
            {
                Ok(())
            }
            res => res,
        }
    }
}

async fn recv_msg_with_fds_async(stream: &UnixStream) -> Result<(Vec<u8>, Vec<OwnedFd>), Error> {
    loop {
        stream.ready(Interest::READABLE).await.map_err(Error::Io)?;
        match stream.try_io(Interest::READABLE, || recv_msg_with_fds(stream.as_raw_fd())) {
            Ok(res) => return Ok(res),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(Error::Io(err)),
        }
    }
}

async fn send_json_response_async<T: serde::Serialize>(
    stream: &UnixStream,
    resp: &T,
) -> Result<(), Error> {
    send_json_response_with_fd_async(stream, resp, None).await
}

/// Sends `resp`, with `fd` attached to its first byte if given. A reader that uses `read`
/// rather than `recvmsg` gets the reply alone: the kernel closes the descriptor for it.
async fn send_json_response_with_fd_async<T: serde::Serialize>(
    stream: &UnixStream,
    resp: &T,
    fd: Option<BorrowedFd<'_>>,
) -> Result<(), Error> {
    let mut encoded = serde_json::to_vec(resp).map_err(Error::Json)?;
    // A VMM with a session reads the reply up to here, as the connection stays open.
    encoded.push(b'\n');
    let mut written = 0usize;
    if let Some(fd) = fd {
        let raw = [fd.as_raw_fd()];
        written = loop {
            stream.ready(Interest::WRITABLE).await.map_err(Error::Io)?;
            match stream.try_io(Interest::WRITABLE, || {
                send_some_with_fds(stream.as_raw_fd(), &encoded, &raw)
            }) {
                Ok(n) => break n,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(Error::Io(err)),
            }
        };
    }
    while written < encoded.len() {
        stream.ready(Interest::WRITABLE).await.map_err(Error::Io)?;
        match stream.try_write(&encoded[written..]) {
            Ok(n) => written += n,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(Error::Io(err)),
        }
    }
    Ok(())
}

/// The name the control socket is bound under, in the same directory as `socket_path`, before
/// it is renamed to `socket_path`.
fn temporary_socket_path(socket_path: &Path) -> PathBuf {
    let mut name = socket_path.file_name().unwrap_or_default().to_owned();
    name.push(".tmp");
    socket_path.with_file_name(name)
}

/// Synchronous client helper that sends a `VmRegistrationRequest` and its `SCM_RIGHTS` file
/// descriptors (`shm_fd`, `kick_irqfds`, `wake_eventfds`) to `pylond` and reads the response.
pub fn send_registration(
    socket_path: &Path,
    req: &VmRegistrationRequest,
    shm_fd: RawFd,
    kick_irqfds: &[RawFd],
    wake_eventfds: &[RawFd],
) -> Result<VmRegistrationResponse, Error> {
    let mut stream = StdUnixStream::connect(socket_path).map_err(Error::Io)?;
    let payload = serde_json::to_vec(req).map_err(Error::Json)?;

    let mut all_fds = Vec::with_capacity(1 + kick_irqfds.len() + wake_eventfds.len());
    all_fds.push(shm_fd);
    all_fds.extend_from_slice(kick_irqfds);
    all_fds.extend_from_slice(wake_eventfds);

    send_msg_with_fds(stream.as_raw_fd(), &payload, &all_fds).map_err(Error::Io)?;
    stream.flush().map_err(Error::Io)?;

    let mut resp_buf = Vec::new();
    stream.read_to_end(&mut resp_buf).map_err(Error::Io)?;
    let resp: VmRegistrationResponse = serde_json::from_slice(&resp_buf).map_err(Error::Json)?;
    Ok(resp)
}

/// Synchronous client helper that sends a `VmPolicyUpdateRequest` over `/run/pylon/pylond.sock`
/// and reads the `VmPolicyUpdateResponse`.
pub fn send_policy_update(
    socket_path: &Path,
    req: &VmPolicyUpdateRequest,
) -> Result<VmPolicyUpdateResponse, Error> {
    let mut stream = StdUnixStream::connect(socket_path).map_err(Error::Io)?;
    let payload = serde_json::to_vec(req).map_err(Error::Json)?;

    send_msg_with_fds(stream.as_raw_fd(), &payload, &[]).map_err(Error::Io)?;
    stream.flush().map_err(Error::Io)?;
    let _ = stream.shutdown(Shutdown::Write);

    let mut resp_buf = Vec::new();
    stream.read_to_end(&mut resp_buf).map_err(Error::Io)?;
    let resp: VmPolicyUpdateResponse = serde_json::from_slice(&resp_buf).map_err(Error::Json)?;
    Ok(resp)
}

/// Synchronous client helper that queries `pylond` over `/run/pylon/pylond.sock`
/// for real-time VM statistics and core residency metering.
pub fn query_vm_stats(socket_path: &Path, vm_id: Option<u64>) -> Result<VmStatsResponse, Error> {
    let mut stream = StdUnixStream::connect(socket_path).map_err(Error::Io)?;
    let req = VmStatsRequest {
        action: Some("stats".to_string()),
        vm_id,
    };
    let payload = serde_json::to_vec(&req).map_err(Error::Json)?;

    send_msg_with_fds(stream.as_raw_fd(), &payload, &[]).map_err(Error::Io)?;
    stream.flush().map_err(Error::Io)?;
    let _ = stream.shutdown(Shutdown::Write);

    let mut resp_buf = Vec::new();
    stream.read_to_end(&mut resp_buf).map_err(Error::Io)?;
    let resp: VmStatsResponse = serde_json::from_slice(&resp_buf).map_err(Error::Json)?;
    Ok(resp)
}

/// Sends a datagram/stream message with `SCM_RIGHTS` file descriptors over a Unix socket.
pub fn send_msg_with_fds(sock_fd: RawFd, payload: &[u8], fds: &[RawFd]) -> io::Result<()> {
    send_some_with_fds(sock_fd, payload, fds).map(|_| ())
}

/// Sends as much of `payload` as the socket takes at once, with `fds` attached to it, and
/// returns how many bytes it sent.
fn send_some_with_fds(sock_fd: RawFd, payload: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    if fds.len() > MAX_REGISTRATION_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "too many file descriptors for SCM_RIGHTS",
        ));
    }

    let mut iov = libc::iovec {
        iov_base: payload.as_ptr().cast_mut().cast::<libc::c_void>(),
        iov_len: payload.len(),
    };

    let fd_bytes = size_of_val(fds);
    // SAFETY: `CMSG_SPACE` is a pure arithmetic macro computing the required buffer size.
    let cmsg_space = unsafe { libc::CMSG_SPACE(fd_bytes as u32) as usize };
    let mut cmsg_buf = vec![0u8; cmsg_space];

    // SAFETY: `msghdr` is plain-old-data and safe to zero-initialize.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;

    if !fds.is_empty() {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
        msg.msg_controllen = cmsg_space;

        // SAFETY: `msg` has a properly sized `msg_control` buffer for `fd_bytes` of ancillary data.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as usize;
            copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fd_bytes);
        }
    }

    // SAFETY: `sock_fd` is a valid socket fd and `msg` points to valid stack/heap buffers.
    let sent = unsafe { libc::sendmsg(sock_fd, &raw const msg, libc::MSG_NOSIGNAL) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sent as usize)
}

/// Receives a message payload and any attached `SCM_RIGHTS` file descriptors from a Unix socket.
pub fn recv_msg_with_fds(sock_fd: RawFd) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
    let mut payload_buf = vec![0u8; MAX_PAYLOAD_BYTES];
    let mut iov = libc::iovec {
        iov_base: payload_buf.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: payload_buf.len(),
    };

    let max_fd_bytes = MAX_REGISTRATION_FDS * size_of::<RawFd>();
    // SAFETY: `CMSG_SPACE` is a pure arithmetic macro computing the required buffer size.
    let cmsg_space = unsafe { libc::CMSG_SPACE(max_fd_bytes as u32) as usize };
    let mut cmsg_buf = vec![0u8; cmsg_space];

    // SAFETY: `msghdr` is plain-old-data and safe to zero-initialize.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_name = null_mut();
    msg.msg_namelen = 0;
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_space;

    // SAFETY: `sock_fd` is a valid socket fd and `msg` points to valid mutable buffers.
    let n = unsafe { libc::recvmsg(sock_fd, &raw mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer closed connection before sending registration",
        ));
    }

    payload_buf.truncate(n as usize);
    let mut received_fds = Vec::new();

    // SAFETY: Iterating over ancillary control headers populated by `recvmsg` within `cmsg_buf`.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_ptr = libc::CMSG_DATA(cmsg);
                let base_len = libc::CMSG_LEN(0) as usize;
                let data_bytes = (*cmsg).cmsg_len.saturating_sub(base_len);
                let fd_count = data_bytes / size_of::<RawFd>();
                for idx in 0..fd_count {
                    let mut raw_fd = [0u8; size_of::<RawFd>()];
                    copy_nonoverlapping(
                        data_ptr.add(idx * raw_fd.len()),
                        raw_fd.as_mut_ptr(),
                        raw_fd.len(),
                    );
                    let raw_fd = RawFd::from_ne_bytes(raw_fd);
                    received_fds.push(OwnedFd::from_raw_fd(raw_fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
        }
    }

    Ok((payload_buf, received_fds))
}

/// Runs a lightweight asynchronous Prometheus HTTP metrics exporter on `bind_addr`.
pub async fn run_prometheus_server(
    bind_addr: String,
    vm_snapshot: Arc<VmSnapshot>,
    engine: Arc<EngineCounters>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => {
            info!("Prometheus metrics server listening on http://{bind_addr}/metrics");
            l
        }
        Err(err) => {
            warn!("Failed to bind Prometheus metrics server on {bind_addr}: {err}");
            return;
        }
    };

    let mut limit = ConnectionLimit::new("Metrics server");
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accept_res = listener.accept() => {
                let (mut stream, _) = match accept_res {
                    Ok(conn) => conn,
                    Err(err) => {
                        limit.accept_failed(&err).await;
                        continue;
                    }
                };
                let Some(permit) = limit.admit() else {
                    continue;
                };
                let snapshot = Arc::clone(&vm_snapshot);
                let engine = Arc::clone(&engine);
                limit.spawn(permit, async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let path = req_str
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    if path == "/metrics" || path == "/" {
                        let mut body = String::new();
                        body.push_str("# HELP pylon_vm_allocated_cores Current physical cores assigned to VM\n");
                        body.push_str("# TYPE pylon_vm_allocated_cores gauge\n");
                        body.push_str("# HELP pylon_vm_core_microseconds_total Total physical core microseconds allocated to VM\n");
                        body.push_str("# TYPE pylon_vm_core_microseconds_total counter\n");
                        body.push_str("# HELP pylon_vm_cooperative_yields_total Total voluntary cooperative core yields\n");
                        body.push_str("# TYPE pylon_vm_cooperative_yields_total counter\n");
                        body.push_str("# HELP pylon_vm_forced_preemptions_total Total forced preemptions when grace period expired\n");
                        body.push_str("# TYPE pylon_vm_forced_preemptions_total counter\n");
                        body.push_str("# HELP pylon_vm_runnable_threads Current guest runnable threads\n");
                        body.push_str("# TYPE pylon_vm_runnable_threads gauge\n");
                        body.push_str("# HELP pylon_vm_min_cores Minimum configured physical cores\n");
                        body.push_str("# TYPE pylon_vm_min_cores gauge\n");
                        body.push_str("# HELP pylon_vm_max_cores Maximum configured physical cores\n");
                        body.push_str("# TYPE pylon_vm_max_cores gauge\n");

                        body.push_str("# HELP pylon_engine_busy_seconds_total Time the engine spent in its sweeps, not counting the pauses between them\n");
                        body.push_str("# TYPE pylon_engine_busy_seconds_total counter\n");
                        body.push_str(&format!("pylon_engine_busy_seconds_total {:.6}\n", engine.busy_ns() as f64 / 1e9));
                        body.push_str("# HELP pylon_engine_sweeps_total Sweeps the engine ran\n");
                        body.push_str("# TYPE pylon_engine_sweeps_total counter\n");
                        body.push_str(&format!("pylon_engine_sweeps_total {}\n", engine.sweeps()));
                        body.push_str("# HELP pylon_engine_sleep_seconds_total Time the adaptive engine spent asleep\n");
                        body.push_str("# TYPE pylon_engine_sleep_seconds_total counter\n");
                        body.push_str(&format!("pylon_engine_sleep_seconds_total {:.6}\n", engine.sleep_ns() as f64 / 1e9));
                        body.push_str("# HELP pylon_engine_wakeups_total Times the adaptive engine woke, by reason\n");
                        body.push_str("# TYPE pylon_engine_wakeups_total counter\n");
                        for reason in WakeReason::ALL {
                            body.push_str(&format!("pylon_engine_wakeups_total{{reason=\"{}\"}} {}\n", reason.label(), engine.wakeups(reason)));
                        }
                        body.push_str("# HELP pylon_engine_wake_latency_microseconds How late the adaptive engine woke against the time it asked for\n");
                        body.push_str("# TYPE pylon_engine_wake_latency_microseconds histogram\n");
                        let wake = &engine.wake_latency;
                        let cumulative = wake.cumulative_buckets();
                        for (le, count) in LATENCY_BUCKETS_US.iter().zip(cumulative.iter()) {
                            body.push_str(&format!("pylon_engine_wake_latency_microseconds_bucket{{le=\"{le}\"}} {count}\n"));
                        }
                        body.push_str(&format!("pylon_engine_wake_latency_microseconds_bucket{{le=\"+Inf\"}} {}\n", cumulative[LATENCY_BUCKETS_US.len()]));
                        body.push_str(&format!("pylon_engine_wake_latency_microseconds_sum {}\n", wake.sum_us()));
                        body.push_str(&format!("pylon_engine_wake_latency_microseconds_count {}\n", wake.count()));
                        body.push_str("# HELP pylon_engine_event_latency_microseconds Time from the scx_pylon record that woke the adaptive engine to its wake-up\n");
                        body.push_str("# TYPE pylon_engine_event_latency_microseconds histogram\n");
                        let event = &engine.event_latency;
                        let cumulative = event.cumulative_buckets();
                        for (le, count) in LATENCY_BUCKETS_US.iter().zip(cumulative.iter()) {
                            body.push_str(&format!("pylon_engine_event_latency_microseconds_bucket{{le=\"{le}\"}} {count}\n"));
                        }
                        body.push_str(&format!("pylon_engine_event_latency_microseconds_bucket{{le=\"+Inf\"}} {}\n", cumulative[LATENCY_BUCKETS_US.len()]));
                        body.push_str(&format!("pylon_engine_event_latency_microseconds_sum {}\n", event.sum_us()));
                        body.push_str(&format!("pylon_engine_event_latency_microseconds_count {}\n", event.count()));

                        let vms = snapshot.load();
                        for vm in vms.iter() {
                            let vid = vm.vm_id();
                            let page = vm.host_page();
                            let num_vcpus = (vm.num_vcpus() as usize).min(MAX_VCPUS);
                            let mut current_cores = 0u32;
                            for vcpu_slot in page.vcpus.iter().take(num_vcpus) {
                                if vcpu_slot.assigned_pcpu.load(Ordering::Acquire) != PCPU_UNASSIGNED
                                    && vcpu_slot.state.load(Ordering::Acquire) != VCPU_STATE_PARKED
                                {
                                    current_cores += 1;
                                }
                            }
                            let runnable = vm.shared_page().telemetry.runnable_threads.load(Ordering::Acquire);
                            body.push_str(&format!("pylon_vm_allocated_cores{{vm_id=\"{vid}\"}} {current_cores}\n"));
                            body.push_str(&format!("pylon_vm_core_microseconds_total{{vm_id=\"{vid}\"}} {}\n", vm.allocated_core_usec()));
                            body.push_str(&format!("pylon_vm_cooperative_yields_total{{vm_id=\"{vid}\"}} {}\n", vm.cooperative_yield_count()));
                            body.push_str(&format!("pylon_vm_forced_preemptions_total{{vm_id=\"{vid}\"}} {}\n", vm.forced_preempt_count()));
                            body.push_str(&format!("pylon_vm_runnable_threads{{vm_id=\"{vid}\"}} {runnable}\n"));
                            body.push_str(&format!("pylon_vm_min_cores{{vm_id=\"{vid}\"}} {}\n", vm.min_cores()));
                            body.push_str(&format!("pylon_vm_max_cores{{vm_id=\"{vid}\"}} {}\n", vm.max_cores()));
                        }

                        body.push_str("# HELP pylon_vm_handoffs_without_park_total Revocations handed over although the donor vCPU never parked\n");
                        body.push_str("# TYPE pylon_vm_handoffs_without_park_total counter\n");
                        for vm in vms.iter() {
                            body.push_str(&format!(
                                "pylon_vm_handoffs_without_park_total{{vm_id=\"{}\"}} {}\n",
                                vm.vm_id(),
                                vm.handoff_without_park_count()
                            ));
                        }
                        body.push_str("# HELP pylon_vm_woken_vcpu_microseconds_total Time parked vCPUs spent woken by KVM, by whether the VM owned a core\n");
                        body.push_str("# TYPE pylon_vm_woken_vcpu_microseconds_total counter\n");
                        for vm in vms.iter() {
                            let vid = vm.vm_id();
                            body.push_str(&format!(
                                "pylon_vm_woken_vcpu_microseconds_total{{vm_id=\"{vid}\",cores=\"owned\"}} {}\n",
                                vm.woken_shared_usec()
                            ));
                            body.push_str(&format!(
                                "pylon_vm_woken_vcpu_microseconds_total{{vm_id=\"{vid}\",cores=\"none\"}} {}\n",
                                vm.woken_unowned_usec()
                            ));
                        }
                        let histograms: [MetricHistogram; 3] = [
                            (
                                "pylon_vm_park_latency_microseconds",
                                "Time from a revocation request to the donor vCPU parking, for donors that parked before the handoff (see pylon_vm_handoffs_without_park_total)",
                                VmHandle::park_latency,
                            ),
                            (
                                "pylon_vm_wake_latency_microseconds",
                                "Time from assigning a core to a vCPU to that vCPU running",
                                VmHandle::wake_latency,
                            ),
                            (
                                "pylon_vm_handoff_latency_microseconds",
                                "Time from a revocation request to the recipient vCPU running",
                                VmHandle::handoff_latency,
                            ),
                        ];
                        for (name, help, histogram) in histograms {
                            body.push_str(&format!("# HELP {name} {help}\n# TYPE {name} histogram\n"));
                            for vm in vms.iter() {
                                write_histogram(&mut body, name, vm.vm_id(), histogram(vm));
                            }
                        }

                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                });
            }
        }
    }
}

/// A per-VM histogram metric: its name, its help text, and how to read it from a VM.
type MetricHistogram = (
    &'static str,
    &'static str,
    fn(&VmHandle) -> &LatencyHistogram,
);

/// Appends `histogram` as the Prometheus histogram `name` for `vm_id`.
fn write_histogram(body: &mut String, name: &str, vm_id: u64, histogram: &LatencyHistogram) {
    let cumulative = histogram.cumulative_buckets();
    for (bound, count) in LATENCY_BUCKETS_US.iter().zip(cumulative.iter()) {
        body.push_str(&format!(
            "{name}_bucket{{vm_id=\"{vm_id}\",le=\"{bound}\"}} {count}\n"
        ));
    }
    body.push_str(&format!(
        "{name}_bucket{{vm_id=\"{vm_id}\",le=\"+Inf\"}} {}\n{name}_sum{{vm_id=\"{vm_id}\"}} {}\n{name}_count{{vm_id=\"{vm_id}\"}} {}\n",
        cumulative[LATENCY_BUCKETS_US.len()],
        histogram.sum_us(),
        histogram.count()
    ));
}

#[cfg(test)]
mod tests {
    use std::env::temp_dir;
    use std::future::pending;
    use std::process::{Command, id as process_id};
    use std::sync::Mutex;
    use std::thread;

    use super::*;
    use crate::tests::{TestVmRig, build_test_vm};

    /// A `VcpuDomainTable` that records its contents and can refuse inserts.
    #[derive(Default)]
    struct FakeTable {
        entries: Mutex<HashMap<u32, VcpuThread>>,
        refuse: Mutex<bool>,
    }

    impl VcpuDomainTable for FakeTable {
        fn insert(&self, tid: u32, thread: VcpuThread) -> scx_pylon::Result<()> {
            if *self.refuse.lock().unwrap() {
                return Err(scx_pylon::Error::Io(io::Error::other("map full")));
            }
            self.entries.lock().unwrap().insert(tid, thread);
            Ok(())
        }

        fn remove(&self, tid: u32) -> scx_pylon::Result<()> {
            self.entries.lock().unwrap().remove(&tid);
            Ok(())
        }
    }

    #[tokio::test]
    async fn registration_ignores_a_vmm_that_closed_the_socket() {
        let (vmm, daemon) = StdUnixStream::pair().unwrap();
        let req = VmRegistrationRequest {
            vm_id: 1,
            num_vcpus: 1,
            min_cores: 0,
            max_cores: 1,
            priority_weight: 1,
            kick_signal: None,
            wake_by_signal: false,
            session: false,
        };
        // One FD instead of three: rejected, but the reply is still sent.
        let payload = serde_json::to_vec(&req).unwrap();
        let null = fs::File::open("/dev/null").unwrap();
        send_msg_with_fds(vmm.as_raw_fd(), &payload, &[null.as_raw_fd()]).unwrap();
        drop(vmm);

        daemon.set_nonblocking(true).unwrap();
        let daemon = UnixStream::from_std(daemon).unwrap();
        let snapshot = Arc::new(VmSnapshot::from_pointee(Vec::new()));
        handle_client_connection(daemon, snapshot, false)
            .await
            .unwrap();
    }

    /// The control socket appears at its path only once it accepts connections and has its
    /// mode, and the name it was bound under is gone.
    #[tokio::test]
    async fn control_socket_appears_once_it_listens() {
        let dir = temp_dir().join(format!("pylond-ready-{}", process_id()));
        fs::create_dir_all(&dir).unwrap();
        let socket_path = dir.join("pylond.sock");
        let control =
            ControlPlane::new(&socket_path, Arc::new(VmSnapshot::from_pointee(Vec::new())))
                .with_socket_permissions(Some(0o660), None);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move { control.run(shutdown_rx).await });

        let deadline = Instant::now() + Duration::from_secs(2);
        while !socket_path.exists() {
            assert!(Instant::now() < deadline, "control socket did not appear");
            sleep(Duration::from_micros(100)).await;
        }
        StdUnixStream::connect(&socket_path).unwrap();
        let mode = fs::metadata(&socket_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o660);
        assert!(!temporary_socket_path(&socket_path).exists());

        shutdown_tx.send(true).unwrap();
        task.await.unwrap().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Registers `rig`'s VM over a socket pair, with `scx_pylon` attached or not, and returns
    /// the reply and the VMs registered afterwards.
    async fn register(rig: &TestVmRig, scx_attached: bool) -> (VmRegistrationResponse, usize) {
        let (mut vmm, daemon) = StdUnixStream::pair().unwrap();
        let mut fds = vec![rig.shm_fd.as_raw_fd()];
        fds.extend(rig.kick_fds.iter().map(AsRawFd::as_raw_fd));
        fds.extend(rig.wake_fds.iter().map(AsRawFd::as_raw_fd));
        let payload = serde_json::to_vec(&rig.req).unwrap();
        send_msg_with_fds(vmm.as_raw_fd(), &payload, &fds).unwrap();

        daemon.set_nonblocking(true).unwrap();
        let daemon = UnixStream::from_std(daemon).unwrap();
        let snapshot = Arc::new(VmSnapshot::from_pointee(Vec::new()));
        handle_client_connection(daemon, Arc::clone(&snapshot), scx_attached)
            .await
            .unwrap();
        let mut reply = Vec::new();
        vmm.read_to_end(&mut reply).unwrap();
        (
            serde_json::from_slice(&reply).unwrap(),
            snapshot.load().len(),
        )
    }

    /// A VM that parks vCPUs inside KVM needs `scx_pylon` to keep its woken vCPUs on its own
    /// cores, so it isn't registered without it. A VM that parks in the VMM is.
    #[tokio::test]
    async fn registration_of_a_vm_parking_inside_kvm_needs_scx() {
        let mut rig = build_test_vm(1, 1, 0, 1, 1);
        rig.req.wake_by_signal = true;
        let (resp, registered) = register(&rig, false).await;
        assert!(!resp.accepted);
        assert!(resp.message.contains("park=vmm"), "{}", resp.message);
        assert_eq!(registered, 0);

        let (resp, registered) = register(&rig, true).await;
        assert!(resp.accepted, "{}", resp.message);
        assert_eq!(registered, 1);

        rig.req.wake_by_signal = false;
        let (resp, registered) = register(&rig, false).await;
        assert!(resp.accepted, "{}", resp.message);
        assert_eq!(registered, 1);
    }

    /// A VMM that asks for a session keeps its connection after the reply: `pylond` removes
    /// the VM once the VMM closes it, and the VMM sees end of file once `pylond` lets the VM
    /// go.
    #[tokio::test]
    async fn a_session_lasts_as_long_as_the_registration() {
        let mut rig = build_test_vm(1, 1, 0, 1, 1);
        rig.req.session = true;
        let (vmm, daemon) = StdUnixStream::pair().unwrap();
        let mut fds = vec![rig.shm_fd.as_raw_fd()];
        fds.extend(rig.kick_fds.iter().map(AsRawFd::as_raw_fd));
        fds.extend(rig.wake_fds.iter().map(AsRawFd::as_raw_fd));
        let payload = serde_json::to_vec(&rig.req).unwrap();
        send_msg_with_fds(vmm.as_raw_fd(), &payload, &fds).unwrap();

        daemon.set_nonblocking(true).unwrap();
        let daemon = UnixStream::from_std(daemon).unwrap();
        let snapshot = Arc::new(VmSnapshot::from_pointee(Vec::new()));
        handle_client_connection(daemon, Arc::clone(&snapshot), false)
            .await
            .unwrap();

        // The reply is one line, and the connection outlives the task that served it.
        let mut reader = io::BufReader::new(vmm.try_clone().unwrap());
        let mut line = String::new();
        io::BufRead::read_line(&mut reader, &mut line).unwrap();
        let resp: VmRegistrationResponse = serde_json::from_str(&line).unwrap();
        assert!(resp.accepted && resp.session, "{resp:?}");
        assert!(line.ends_with('\n'));
        assert!(!snapshot.load()[0].session_closed());
        assert_eq!(ControlPlane::remove_exited_vms(&snapshot), 0);

        // Removing the VM closes the session.
        let vm = snapshot.load()[0].clone();
        snapshot.store(Arc::new(Vec::new()));
        drop(vm);
        vmm.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());

        // A VMM closing its end removes the VM.
        let (resp, registered, vmm) = register_with_session(&rig).await;
        assert!(resp.session);
        assert_eq!(registered.load().len(), 1);
        drop(vmm);
        wait_for_session_close(&registered);
        assert_eq!(ControlPlane::remove_exited_vms(&registered), 1);
        assert!(registered.load().is_empty());
    }

    /// A running VMM keeps its `vm_id` while its session is open. Once it closes the session,
    /// as a live migration's source does, another VMM may register the id at once, before the
    /// prune removes the first registration (`spec/13-live-migration.md` §3.4).
    #[tokio::test]
    async fn a_closed_session_frees_the_vm_id() {
        let mut rig = build_test_vm(1, 1, 0, 1, 1);
        rig.req.session = true;
        let snapshot = Arc::new(VmSnapshot::from_pointee(Vec::new()));
        let (resp, source) = register_into(&rig, &snapshot).await;
        assert!(resp.accepted, "{}", resp.message);

        let (resp, _refused) = register_into(&rig, &snapshot).await;
        assert!(!resp.accepted);
        assert!(
            resp.message.contains("already registered"),
            "{}",
            resp.message
        );

        drop(source);
        wait_for_session_close(&snapshot);
        let (resp, _destination) = register_into(&rig, &snapshot).await;
        assert!(resp.accepted, "{}", resp.message);
        assert_eq!(snapshot.load().len(), 1);
        assert!(!snapshot.load()[0].session_closed());
    }

    /// Waits for the only registered VM's session to read as closed. A child that another test
    /// spawns holds a copy of the VMM's end until it execs, so a close takes effect only then.
    fn wait_for_session_close(snapshot: &VmSnapshot) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !snapshot.load()[0].session_closed() {
            assert!(Instant::now() < deadline, "The session did not close");
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Registers `rig`'s VM into `snapshot` and returns the reply and the VMM's end of the
    /// connection.
    async fn register_into(
        rig: &TestVmRig,
        snapshot: &Arc<VmSnapshot>,
    ) -> (VmRegistrationResponse, StdUnixStream) {
        let (vmm, daemon) = StdUnixStream::pair().unwrap();
        let mut fds = vec![rig.shm_fd.as_raw_fd()];
        fds.extend(rig.kick_fds.iter().map(AsRawFd::as_raw_fd));
        fds.extend(rig.wake_fds.iter().map(AsRawFd::as_raw_fd));
        let payload = serde_json::to_vec(&rig.req).unwrap();
        send_msg_with_fds(vmm.as_raw_fd(), &payload, &fds).unwrap();

        daemon.set_nonblocking(true).unwrap();
        let daemon = UnixStream::from_std(daemon).unwrap();
        handle_client_connection(daemon, Arc::clone(snapshot), false)
            .await
            .unwrap();
        let mut line = String::new();
        io::BufRead::read_line(&mut io::BufReader::new(&vmm), &mut line).unwrap();
        (serde_json::from_str(&line).unwrap(), vmm)
    }

    /// Registers `rig`'s VM with a session and returns the reply, the registered VMs and the
    /// VMM's end of the session.
    async fn register_with_session(
        rig: &TestVmRig,
    ) -> (VmRegistrationResponse, Arc<VmSnapshot>, StdUnixStream) {
        let (vmm, daemon) = StdUnixStream::pair().unwrap();
        let mut fds = vec![rig.shm_fd.as_raw_fd()];
        fds.extend(rig.kick_fds.iter().map(AsRawFd::as_raw_fd));
        fds.extend(rig.wake_fds.iter().map(AsRawFd::as_raw_fd));
        let payload = serde_json::to_vec(&rig.req).unwrap();
        send_msg_with_fds(vmm.as_raw_fd(), &payload, &fds).unwrap();

        daemon.set_nonblocking(true).unwrap();
        let daemon = UnixStream::from_std(daemon).unwrap();
        let snapshot = Arc::new(VmSnapshot::from_pointee(Vec::new()));
        handle_client_connection(daemon, Arc::clone(&snapshot), false)
            .await
            .unwrap();
        let mut line = String::new();
        io::BufRead::read_line(&mut io::BufReader::new(&vmm), &mut line).unwrap();
        (serde_json::from_str(&line).unwrap(), snapshot, vmm)
    }

    /// `pylond` sends the engine doorbell with its reply (`spec/11-adaptive-engine.md` §3.5): a
    /// VMM that receives it with `recvmsg` reaches the engine through it, and one that reads the
    /// reply with `read`, as `register_with_session` does, gets the reply alone.
    #[tokio::test]
    async fn the_registration_reply_carries_the_engine_doorbell() {
        let mut rig = build_test_vm(1, 1, 0, 1, 1);
        rig.req.session = true;
        let (vmm, daemon) = StdUnixStream::pair().unwrap();
        let mut fds = vec![rig.shm_fd.as_raw_fd()];
        fds.extend(rig.kick_fds.iter().map(AsRawFd::as_raw_fd));
        fds.extend(rig.wake_fds.iter().map(AsRawFd::as_raw_fd));
        let payload = serde_json::to_vec(&rig.req).unwrap();
        send_msg_with_fds(vmm.as_raw_fd(), &payload, &fds).unwrap();
        daemon.set_nonblocking(true).unwrap();
        let daemon = UnixStream::from_std(daemon).unwrap();
        let snapshot = Arc::new(VmSnapshot::from_pointee(Vec::new()));
        handle_client_connection(daemon, Arc::clone(&snapshot), false)
            .await
            .unwrap();

        let (reply, received) = recv_msg_with_fds(vmm.as_raw_fd()).unwrap();
        let resp: VmRegistrationResponse =
            serde_json::from_slice(reply.strip_suffix(b"\n").unwrap()).unwrap();
        assert!(resp.accepted, "{resp:?}");
        assert_eq!(received.len(), 1);
        crate::write_eventfd(received[0].as_raw_fd()).unwrap();
        let vm = snapshot.load()[0].clone();
        let doorbell = vm.engine_doorbell().unwrap();
        assert_eq!(crate::read_eventfd(doorbell.as_raw_fd()).unwrap(), 1);

        // A VMM that reads the reply with `read` still registers.
        let (resp, registered, _vmm) = register_with_session(&rig).await;
        assert!(resp.accepted, "{resp:?}");
        assert!(registered.load()[0].engine_doorbell().is_some());
    }

    /// Sends a `VmKicksRequest` for `vm_id` with `kicks` over a socket pair to a `pylond`
    /// with `registered`, and returns the reply.
    async fn send_kicks(
        registered: &Arc<VmSnapshot>,
        vm_id: u64,
        kicks: &[OwnedFd],
    ) -> VmKicksResponse {
        let (vmm, daemon) = StdUnixStream::pair().unwrap();
        let req = VmKicksRequest {
            action: KICKS_ACTION.to_owned(),
            vm_id,
        };
        let payload = serde_json::to_vec(&req).unwrap();
        let fds: Vec<RawFd> = kicks.iter().map(AsRawFd::as_raw_fd).collect();
        send_msg_with_fds(vmm.as_raw_fd(), &payload, &fds).unwrap();
        daemon.set_nonblocking(true).unwrap();
        let daemon = UnixStream::from_std(daemon).unwrap();
        handle_client_connection(daemon, Arc::clone(registered), false)
            .await
            .unwrap();
        let mut line = String::new();
        io::BufRead::read_line(&mut io::BufReader::new(&vmm), &mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// The VMM that registered a VM can replace its kick `irqfd`s, as it does for each new
    /// `pylon-kick` device (`spec/06-guest-kick-path.md` §4.2): the engine's next kick writes
    /// the new one. A wrong number of them, or an unknown VM, is refused and changes nothing.
    #[tokio::test]
    async fn the_registering_vmm_replaces_the_kick_irqfds() {
        let mut rig = build_test_vm(1, 2, 0, 2, 1);
        rig.req.session = true;
        let (resp, registered, _vmm) = register_with_session(&rig).await;
        assert!(resp.accepted, "{resp:?}");
        let vm = registered.load()[0].clone();

        let kicks: Vec<OwnedFd> = (0..2).map(|_| create_eventfd().unwrap()).collect();
        let resp = send_kicks(&registered, 1, &kicks).await;
        assert!(resp.accepted, "{resp:?}");
        vm.kick_revoke_irqfd(1).unwrap();
        assert_eq!(crate::read_eventfd(kicks[1].as_raw_fd()).unwrap(), 1);
        crate::read_eventfd(rig.kick_fds[1].as_raw_fd()).unwrap_err();

        let other: Vec<OwnedFd> = (0..2).map(|_| create_eventfd().unwrap()).collect();
        let resp = send_kicks(&registered, 1, &other[..1]).await;
        assert!(!resp.accepted, "one irqfd for two vCPUs: {resp:?}");
        let resp = send_kicks(&registered, 2, &other).await;
        assert!(!resp.accepted, "no VM 2: {resp:?}");
        vm.kick_revoke_irqfd(0).unwrap();
        assert_eq!(crate::read_eventfd(kicks[0].as_raw_fd()).unwrap(), 1);
        crate::read_eventfd(other[0].as_raw_fd()).unwrap_err();
    }

    /// Another process can't point a VM's kicks elsewhere, even as the same user.
    #[tokio::test]
    async fn kicks_from_another_process_are_refused() {
        let TestVmRig {
            handle, kick_fds, ..
        } = build_test_vm(1, 1, 0, 1, 1);
        let mut vmm = Command::new("sleep").arg("10").spawn().unwrap();
        let handle = handle.with_vmm_pid(vmm.id() as i32).unwrap();
        let registered = Arc::new(VmSnapshot::from_pointee(vec![handle.clone()]));

        let kicks = vec![create_eventfd().unwrap()];
        let resp = send_kicks(&registered, 1, &kicks).await;
        assert!(!resp.accepted, "{resp:?}");
        handle.kick_revoke_irqfd(0).unwrap();
        assert_eq!(crate::read_eventfd(kick_fds[0].as_raw_fd()).unwrap(), 1);
        vmm.kill().unwrap();
        vmm.wait().unwrap();
    }

    /// A VMM that doesn't ask for a session (`v0.0.8`) gets today's reply, without
    /// `session`, and the connection closes after it.
    #[tokio::test]
    async fn a_registration_without_a_session_closes_after_the_reply() {
        let rig = build_test_vm(1, 1, 0, 1, 1);
        let (resp, registered) = register(&rig, false).await;
        assert!(resp.accepted && !resp.session, "{resp:?}");
        assert_eq!(registered, 1);
        let json = serde_json::to_string(&resp).unwrap();
        assert!(!json.contains("session"), "{json}");
    }

    /// vCPU `vcpu` of the VM in slot `vm_slot`, whose VMM is `pid`.
    fn thread(pid: u32, vm_slot: u16, vcpu: u16) -> VcpuThread {
        VcpuThread { pid, vm_slot, vcpu }
    }

    #[tokio::test]
    async fn connection_limit_turns_away_connections_beyond_the_cap() {
        let mut limit = ConnectionLimit::new("Test");
        let permits: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| limit.admit().expect("a permit below the cap"))
            .collect();
        assert!(limit.admit().is_none());
        drop(permits);
        assert!(limit.admit().is_some());
    }

    #[tokio::test]
    async fn connection_limit_ends_an_idle_connection_and_frees_its_permit() {
        let mut limit = ConnectionLimit::new("Test");
        limit.timeout = Duration::from_millis(20);
        let permit = limit.admit().unwrap();
        // A client that never sends anything.
        limit.spawn(permit, pending()).await.unwrap();
        assert_eq!(limit.permits.available_permits(), MAX_CONNECTIONS);
    }

    #[test]
    fn sync_vcpu_domains_follows_the_registered_threads() {
        let table = FakeTable::default();
        let mut listed = HashMap::new();

        let first = HashMap::from([
            (10, thread(1, 0, 0)),
            (11, thread(1, 0, 1)),
            (20, thread(2, 1, 0)),
        ]);
        sync_vcpu_domains(&table, &mut listed, first.clone());
        assert_eq!(*table.entries.lock().unwrap(), first);

        // VM 2 is gone, VM 1 lost a thread, thread 11's ID now belongs to VM 3, and VM 1
        // moved to slot 2.
        let second = HashMap::from([(10, thread(1, 2, 0)), (11, thread(3, 0, 0))]);
        sync_vcpu_domains(&table, &mut listed, second.clone());
        assert_eq!(*table.entries.lock().unwrap(), second);
        assert_eq!(listed, *table.entries.lock().unwrap());
    }

    #[test]
    fn sync_vcpu_domains_retries_a_failed_insert() {
        let table = FakeTable::default();
        let mut listed = HashMap::new();
        let current = HashMap::from([(10, thread(1, 0, 0))]);

        *table.refuse.lock().unwrap() = true;
        sync_vcpu_domains(&table, &mut listed, current.clone());
        assert!(listed.is_empty());

        *table.refuse.lock().unwrap() = false;
        sync_vcpu_domains(&table, &mut listed, current.clone());
        assert_eq!(*table.entries.lock().unwrap(), current);
    }

    /// Each published VM gets the lowest slot no other registered VM holds, and a VM that
    /// registers again keeps none of its old one.
    #[test]
    fn publish_vm_handle_gives_the_lowest_free_slot() {
        let snapshot: Arc<VmSnapshot> = Arc::new(VmSnapshot::from_pointee(Vec::new()));
        let vms: Vec<_> = (1..=3).map(|id| build_test_vm(id, 1, 0, 1, 1)).collect();
        for vm in &vms {
            ControlPlane::publish_vm_handle(&snapshot, vm.handle.clone());
        }
        let slots: Vec<_> = vms.iter().map(|vm| vm.handle.vm_slot()).collect();
        assert_eq!(slots, [0, 1, 2]);

        // VM 2's VMM exits and is removed; a new VM takes its slot.
        let remaining: Vec<_> = snapshot
            .load()
            .iter()
            .filter(|vm| vm.vm_id() != 2)
            .cloned()
            .collect();
        snapshot.store(Arc::new(remaining));
        let vm4 = build_test_vm(4, 1, 0, 1, 1);
        ControlPlane::publish_vm_handle(&snapshot, vm4.handle.clone());
        assert_eq!(vm4.handle.vm_slot(), 1);
    }
}
