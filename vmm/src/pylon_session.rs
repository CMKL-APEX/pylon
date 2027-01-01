// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

//! The `pylon-session` thread: registers the VM with `pylond`, finds out when `pylond` goes
//! away, runs the VM unmanaged until a `pylond` listens again, and registers it again
//! (`spec/10-pylond-restart.md`). Around a live migration, it also leaves `pylond` and joins
//! it again, and reports a destination's first registration (`spec/13-live-migration.md`).

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, io, thread};

use log::{info, warn};
use vmm_sys_util::eventfd::EventFd;

use crate::pylon::{Error, PylonVmmState};

/// How often an unmanaged VMM looks for the socket, in case the directory watch misses it.
const SOCKET_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How often the session thread checks that the vCPUs it woke have left `PARKED`, and wakes
/// the rest again: a signal that lands just before a vCPU's `KVM_RUN` sleeps is lost.
const WAKE_RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// How many times the VMM retries a registration that ended without a reply, such as one
/// `pylond` turned away at its connection limit, before it waits for a new socket.
const MAX_RETRIES: u32 = 5;

/// How long a reported first registration retries a `vm_id` that `pylond` says is taken: an
/// older `pylond` frees a migration source's id only at its next prune, a second after the
/// source leaves (`spec/13-live-migration.md` §3.4).
const TAKEN_RETRY_FOR: Duration = Duration::from_secs(2);

/// How often a reported first registration retries a taken `vm_id`.
const TAKEN_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Part of `pylond`'s answer to a registration whose `vm_id` a running VMM holds.
const TAKEN_REASON: &str = "already registered this vm_id";

/// The outcome of a first registration that the VMM waits for: `Ok` once `pylond` accepted
/// the VM, the reason it didn't otherwise.
pub(crate) type Report = Sender<Result<(), Error>>;

/// What the VMM asks of the session thread around a live migration: to leave `pylond`, and
/// to join it again (`spec/13-live-migration.md` §3.3).
pub(crate) struct SessionControl {
    /// Written when `leaving` changes.
    evt: EventFd,
    /// Set while the VM must not be registered.
    leaving: AtomicBool,
    /// Set by `rejoin` while a taken `vm_id` is worth trying again.
    retry_taken: AtomicBool,
    /// Set by the session thread once it has closed its session for a leave.
    left: Mutex<bool>,
    left_changed: Condvar,
}

impl SessionControl {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            evt: EventFd::new(libc::EFD_NONBLOCK)?,
            leaving: AtomicBool::new(false),
            retry_taken: AtomicBool::new(false),
            left: Mutex::new(false),
            left_changed: Condvar::new(),
        })
    }

    /// Asks the session thread to close the VM's session and not to register it again, and
    /// waits up to `timeout` until it has. Returns whether it has.
    pub(crate) fn leave(&self, timeout: Duration) -> bool {
        let mut left = self.left.lock().unwrap();
        *left = false;
        self.leaving.store(true, Ordering::SeqCst);
        let _ = self.evt.write(1);
        let (left, _) = self
            .left_changed
            .wait_timeout_while(left, timeout, |left| !*left)
            .unwrap();
        *left
    }

    /// Lets the session thread register the VM again after `leave`. Does nothing otherwise.
    /// With `retry_taken`, the thread keeps trying while `pylond` says that the `vm_id` is
    /// taken.
    pub(crate) fn rejoin(&self, retry_taken: bool) {
        self.retry_taken.store(retry_taken, Ordering::SeqCst);
        if self.leaving.swap(false, Ordering::SeqCst) {
            let _ = self.evt.write(1);
        }
    }

    fn is_leaving(&self) -> bool {
        self.leaving.load(Ordering::SeqCst)
    }

    fn acknowledge_leave(&self) {
        *self.left.lock().unwrap() = true;
        self.left_changed.notify_all();
    }
}

/// Starts the `pylon-session` thread for `state`, which ends once `state` is dropped. With
/// `report`, the thread sends the outcome of its first registration there, and ends if it
/// fails instead of waiting for a `pylond`.
pub(crate) fn spawn(
    state: Weak<PylonVmmState>,
    socket_path: PathBuf,
    stop: Arc<EventFd>,
    control: Arc<SessionControl>,
    report: Option<Report>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("pylon-session".to_owned())
        .spawn(move || run(&state, &socket_path, &stop, &control, report))
        .map(drop)
}

/// The socket's identity: a new `pylond` binds a new socket. A new socket can get the inode
/// number of the one it replaces (on `tmpfs`, for one), so its change time, which the bind and
/// the rename into place set, tells the two apart.
fn socket_identity(path: &Path) -> Option<(u64, u64, i64, i64)> {
    fs::metadata(path)
        .ok()
        .map(|m| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

/// How a registration attempt ended.
enum Attempt {
    /// `pylond` keeps a session.
    Session(UnixStream),
    /// `pylond` accepted the VM without a session (`pylond` 0.0.8): it can't tell the VMM when
    /// it goes away, so there is nothing more to do.
    NoSession,
    /// Refused, or nothing listens at the socket: wait for a new socket, unless the `vm_id`
    /// is taken and expected to become free.
    Refused(Error),
    /// No reply: try again soon.
    NoReply(Error),
}

fn attempt(state: &PylonVmmState, socket_path: &Path) -> Attempt {
    let vm_id = state.config().vm_id;
    state.reset_for_registration();
    state.set_managed();
    let result = state.register_with_daemon(socket_path);
    let attempt = match result {
        Ok(Some(stream)) => {
            info!(
                "Pylon: registered VM {vm_id} with pylond, parking vCPUs {}",
                state.park_location()
            );
            return Attempt::Session(stream);
        }
        Ok(None) => {
            info!(
                "Pylon: registered VM {vm_id} with pylond, parking vCPUs {}; this pylond \
                 can't tell the VMM when it stops",
                state.park_location()
            );
            return Attempt::NoSession;
        }
        Err(e @ (Error::DaemonConnect(_) | Error::DaemonRejected(_))) => Attempt::Refused(e),
        Err(e) => {
            warn!("Pylon: failed to register VM {vm_id} with pylond at {socket_path:?}: {e}");
            Attempt::NoReply(e)
        }
    };
    state.set_unmanaged();
    attempt
}

/// Sends `outcome` to `report`, if the VMM waits for it, once.
fn send_report(report: &mut Option<Report>, outcome: Result<(), Error>) {
    if let Some(report) = report.take() {
        let _ = report.send(outcome);
    }
}

fn run(
    state: &Weak<PylonVmmState>,
    socket_path: &Path,
    stop: &EventFd,
    control: &SessionControl,
    mut report: Option<Report>,
) {
    let watch = DirWatch::new(socket_path)
        .inspect_err(|e| warn!("Pylon: can't watch for the pylond socket {socket_path:?}: {e}"))
        .ok();
    // The socket last tried, which isn't tried again unless a registration had no reply.
    let mut tried = None;
    let mut retries = 0;
    let taken_until = Instant::now() + TAKEN_RETRY_FOR;
    // When a source that joins again tries its taken `vm_id` next.
    let mut rejoin_at: Option<Instant> = None;
    loop {
        if control.is_leaving() {
            // A live migration's source, paused: no session, and no registration until the
            // VMM asks for one again (`spec/13-live-migration.md` §3.3).
            let Some(vmm) = state.upgrade() else {
                return;
            };
            vmm.set_unmanaged();
            drop(vmm);
            control.acknowledge_leave();
            if let Wait::Stop = wait_for(watch.as_ref(), stop, &control.evt, SOCKET_POLL_INTERVAL) {
                return;
            }
            // Joining again tries the socket at once.
            tried = None;
            retries = 0;
            rejoin_at = None;
            continue;
        }
        let Some(vmm) = state.upgrade() else {
            return;
        };
        let identity = socket_identity(socket_path);
        if identity.is_none() && report.is_some() {
            send_report(
                &mut report,
                Err(Error::DaemonConnect(io::Error::new(
                    io::ErrorKind::NotFound,
                    "the socket doesn't exist",
                ))),
            );
            return;
        }
        // Other files changing in the socket's directory also end a wait, so the time of the
        // next try is kept apart from it.
        let until_rejoin = rejoin_at
            .filter(|_| identity.is_some())
            .map(|at| at.saturating_duration_since(Instant::now()));
        let mut wait = until_rejoin.unwrap_or(SOCKET_POLL_INTERVAL);
        let rejoin_due = until_rejoin == Some(Duration::ZERO);
        if identity.is_some() && (identity != tried || retries > 0 || rejoin_due) {
            if !vmm.all_vcpus_running() {
                // A vCPU the last `pylond` parked hasn't run yet: register only once it has
                // (`spec/10-pylond-restart.md` §6 V5).
                vmm.wake_parked_vcpus();
                drop(vmm);
                match wait_for(watch.as_ref(), stop, &control.evt, WAKE_RETRY_INTERVAL) {
                    Wait::Stop => return,
                    Wait::Created => tried = None,
                    Wait::Timeout | Wait::Control => {}
                }
                continue;
            }
            tried = identity;
            let rejoining = rejoin_at.take().is_some();
            match attempt(&vmm, socket_path) {
                Attempt::Session(stream) => {
                    send_report(&mut report, Ok(()));
                    retries = 0;
                    drop(vmm);
                    let end = loop {
                        match wait_for_end(&stream, stop, &control.evt) {
                            // A join asked for after a leave the thread hadn't seen yet.
                            End::Control if !control.is_leaving() => {}
                            end => break end,
                        }
                    };
                    match end {
                        End::Stop => return,
                        // Dropping the stream ends the session; the loop's start leaves.
                        End::Control => continue,
                        End::Closed => {}
                    }
                    let Some(vmm) = state.upgrade() else {
                        return;
                    };
                    control.retry_taken.store(false, Ordering::SeqCst);
                    if vmm.set_unmanaged() {
                        warn!(
                            "Pylon: pylond closed the session of VM {}; it runs unmanaged \
                             until a pylond listens at {socket_path:?} again",
                            vmm.config().vm_id
                        );
                    }
                    continue;
                }
                Attempt::NoSession => {
                    send_report(&mut report, Ok(()));
                    return;
                }
                Attempt::Refused(e) => {
                    retries = 0;
                    let vm_id = vmm.config().vm_id;
                    if report.is_none()
                        && is_taken(&e)
                        && control.retry_taken.load(Ordering::SeqCst)
                    {
                        if !rejoining {
                            warn!(
                                "Pylon: failed to register VM {vm_id} with pylond at \
                                 {socket_path:?}: {e}; it runs unmanaged and tries again every \
                                 {SOCKET_POLL_INTERVAL:?}"
                            );
                        }
                        wait = SOCKET_POLL_INTERVAL;
                        rejoin_at = Some(Instant::now() + wait);
                    } else {
                        warn!(
                            "Pylon: failed to register VM {vm_id} with pylond at \
                             {socket_path:?}: {e}; it runs unmanaged until a pylond listens \
                             there again"
                        );
                    }
                    if report.is_some() {
                        if !is_taken(&e) || Instant::now() >= taken_until {
                            send_report(&mut report, Err(e));
                            return;
                        }
                        tried = None;
                        wait = TAKEN_RETRY_INTERVAL;
                    }
                }
                Attempt::NoReply(e) => {
                    retries += 1;
                    if retries > MAX_RETRIES {
                        if report.is_some() {
                            send_report(&mut report, Err(e));
                            return;
                        }
                        retries = 0;
                    } else {
                        wait = retry_delay();
                    }
                }
            }
        }
        drop(vmm);
        match wait_for(watch.as_ref(), stop, &control.evt, wait) {
            Wait::Stop => return,
            // The socket's name was created or moved into place: a new `pylond`, whatever
            // its identity.
            Wait::Created => tried = None,
            Wait::Timeout | Wait::Control => {}
        }
    }
}

/// Whether `pylond` refused a registration because a running VMM holds its `vm_id`.
fn is_taken(e: &Error) -> bool {
    matches!(e, Error::DaemonRejected(reason) if reason.contains(TAKEN_REASON))
}

/// Between 100 ms and 1 s, varying between VMMs, so that VMMs turned away together don't
/// come back together.
fn retry_delay() -> Duration {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    Duration::from_millis(100 + u64::from(nanos % 900))
}

/// Polls `fds` for input for up to `timeout` (`None`: no limit), and returns which are ready.
fn poll_in(fds: &[RawFd], timeout: Option<Duration>) -> Vec<bool> {
    let mut pollfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let timeout_ms = timeout.map_or(-1, |t| t.as_millis().min(i32::MAX as u128) as i32);
    // SAFETY: `pollfds` is a valid array of `pollfds.len()` entries for the call.
    let ret = unsafe {
        libc::poll(
            pollfds.as_mut_ptr(),
            pollfds.len() as libc::nfds_t,
            timeout_ms,
        )
    };
    if ret <= 0 {
        return vec![false; fds.len()];
    }
    pollfds.iter().map(|p| p.revents != 0).collect()
}

/// How a wait for the socket ended.
enum Wait {
    /// The VMM state is gone (`stop`).
    Stop,
    /// The VMM asked to leave `pylond` or to join it again (`SessionControl`).
    Control,
    /// A file of the socket's name was created or moved into its directory.
    Created,
    /// The timeout passed, or something else changed in the directory.
    Timeout,
}

/// Waits up to `timeout`, until something is created in the socket's directory, or until
/// `control` is written.
fn wait_for(
    watch: Option<&DirWatch>,
    stop: &EventFd,
    control: &EventFd,
    timeout: Duration,
) -> Wait {
    let mut fds = vec![stop.as_raw_fd(), control.as_raw_fd()];
    if let Some(watch) = watch {
        fds.push(watch.fd.as_raw_fd());
    }
    let ready = poll_in(&fds, Some(timeout));
    if ready[0] {
        return Wait::Stop;
    }
    if ready[1] {
        let _ = control.read();
        return Wait::Control;
    }
    if ready.get(2) == Some(&true)
        && let Some(watch) = watch
        && watch.drain()
    {
        return Wait::Created;
    }
    Wait::Timeout
}

/// How a session ended.
enum End {
    /// The VMM state is gone (`stop`).
    Stop,
    /// The VMM asked to leave `pylond` (`SessionControl`).
    Control,
    /// `pylond` closed the session.
    Closed,
}

/// Waits until `pylond` closes the session, the VMM state is gone, or `control` is written.
fn wait_for_end(stream: &UnixStream, stop: &EventFd, control: &EventFd) -> End {
    let mut buf = [0u8; 64];
    loop {
        let ready = poll_in(
            &[stop.as_raw_fd(), control.as_raw_fd(), stream.as_raw_fd()],
            None,
        );
        if ready[0] {
            return End::Stop;
        }
        if ready[1] {
            let _ = control.read();
            return End::Control;
        }
        if !ready[2] {
            continue;
        }
        // `pylond` sends nothing over a session: anything it sends is read and dropped.
        match io::Read::read(&mut &*stream, &mut buf) {
            Ok(0) => return End::Closed,
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return End::Closed,
        }
    }
}

/// An `inotify` watch on the socket's directory, for files created or moved into it: `pylond`
/// binds its socket under a temporary name and renames it into place.
struct DirWatch {
    fd: OwnedFd,
    /// The socket's file name, which the events are matched against.
    name: Vec<u8>,
}

impl DirWatch {
    fn new(socket_path: &Path) -> io::Result<Self> {
        let dir = match socket_path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let name = socket_path
            .file_name()
            .map(|name| name.as_bytes().to_vec())
            .unwrap_or_default();
        let dir = CString::new(dir.as_os_str().as_bytes()).map_err(io::Error::other)?;
        // SAFETY: `inotify_init1` takes flags and returns a new file descriptor or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new file descriptor owned by nothing else.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: `fd` is an inotify instance and `dir` a NUL-terminated path.
        let wd = unsafe {
            libc::inotify_add_watch(
                fd.as_raw_fd(),
                dir.as_ptr(),
                libc::IN_CREATE | libc::IN_MOVED_TO,
            )
        };
        if wd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, name })
    }

    /// Reads the pending events, and returns whether one names the socket.
    fn drain(&self) -> bool {
        // Aligned for `inotify_event`, and large enough for any one event.
        #[repr(C, align(8))]
        struct Buf([u8; 4096]);
        let mut buf = Buf([0; 4096]);
        let mut named = false;
        loop {
            // SAFETY: `buf` is valid for its length; the fd is non-blocking.
            let len =
                unsafe { libc::read(self.fd.as_raw_fd(), buf.0.as_mut_ptr().cast(), buf.0.len()) };
            let Ok(len) = usize::try_from(len) else {
                return named;
            };
            if len == 0 {
                return named;
            }
            named |= events_name(&buf.0[..len], &self.name);
        }
    }
}

/// Whether one of the `inotify` events in `events`, as read from an inotify fd, names `name`.
fn events_name(events: &[u8], name: &[u8]) -> bool {
    const HEADER: usize = size_of::<libc::inotify_event>();
    let mut at = 0;
    while at + HEADER <= events.len() {
        // The header's `len` field: the length of the NUL-padded name that follows it.
        let len_at = at + HEADER - size_of::<u32>();
        let len = u32::from_ne_bytes(events[len_at..len_at + 4].try_into().unwrap()) as usize;
        let end = (at + HEADER + len).min(events.len());
        let event_name = &events[at + HEADER..end];
        let event_name = event_name.split(|&b| b == 0).next().unwrap_or_default();
        if !name.is_empty() && event_name == name {
            return true;
        }
        at += HEADER + len;
    }
    false
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use tempfile::TempDir;

    use super::*;

    /// A watch names the socket only when the socket's own name is created or moved in.
    #[test]
    fn test_dir_watch_reports_the_socket_by_name() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("pylond.sock");
        let watch = DirWatch::new(&sock_path).unwrap();
        assert!(!watch.drain());

        fs::write(dir.path().join("other"), b"").unwrap();
        assert!(!watch.drain());

        let tmp_path = dir.path().join("pylond.sock.tmp");
        let _listener = UnixListener::bind(&tmp_path).unwrap();
        assert!(!watch.drain());
        fs::rename(&tmp_path, &sock_path).unwrap();
        assert!(watch.drain());
        assert!(!watch.drain());
    }

    /// A socket bound again at the same path doesn't look like the one it replaces, even if
    /// it gets the same inode number.
    #[test]
    fn test_a_new_socket_has_a_new_identity() {
        let dir = TempDir::new().unwrap();
        let sock_path = dir.path().join("pylond.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let old = socket_identity(&sock_path).unwrap();
        drop(listener);
        fs::remove_file(&sock_path).unwrap();
        thread::sleep(Duration::from_millis(20));
        let _listener = UnixListener::bind(&sock_path).unwrap();
        assert_ne!(socket_identity(&sock_path), Some(old));
    }
}
