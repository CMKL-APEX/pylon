// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

//! How the adaptive engine sleeps between sweeps, and the settings that let it wake quickly
//! (`spec/11-adaptive-engine.md` §3.2, §3.9).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::{fs, io, ptr};

use log::{info, warn};

/// Waits for a time or for one of the descriptors in an `epoll` set, whichever comes first.
///
/// The wait is a `ppoll` on the `epoll` descriptor, whose timeout is in nanoseconds: unlike
/// `epoll_pwait2`, it is in every C library `pylond` builds against.
#[derive(Debug)]
pub struct EngineSleeper {
    epoll: OwnedFd,
}

impl EngineSleeper {
    /// Creates a sleeper with an empty `epoll` set.
    pub fn new() -> io::Result<Self> {
        // SAFETY: `epoll_create1` takes no pointers; a negative return is an error.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a new descriptor that nothing else owns.
        let epoll = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { epoll })
    }

    /// Sleeps for up to `nanos` nanoseconds, or until a descriptor in the set is readable.
    /// Returns whether one is. A signal ends the sleep early, which costs only a sweep.
    pub fn sleep(&self, nanos: u64) -> bool {
        let timeout = libc::timespec {
            tv_sec: (nanos / 1_000_000_000) as libc::time_t,
            tv_nsec: (nanos % 1_000_000_000) as libc::c_long,
        };
        let mut pfd = libc::pollfd {
            fd: self.epoll.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` and `timeout` are valid for the call; a null signal mask leaves the
        // thread's mask as it is.
        let rc = unsafe { libc::ppoll(&raw mut pfd, 1, &raw const timeout, ptr::null()) };
        rc > 0
    }
}

/// Limits how long the engine's CPU may take to leave an idle state, through its PM QoS
/// resume latency, and restores the old limit when dropped.
#[derive(Debug)]
pub struct ResumeLatencyLimit {
    path: PathBuf,
    old: String,
}

impl ResumeLatencyLimit {
    /// Sets `cpu`'s resume latency limit to `usec` microseconds. The file reads `0` for no
    /// limit and `n/a` for none at all, and writing back what it read restores either.
    pub fn set(cpu: usize, usec: u64) -> io::Result<Self> {
        let path = PathBuf::from(format!(
            "/sys/devices/system/cpu/cpu{cpu}/power/pm_qos_resume_latency_us"
        ));
        let old = fs::read_to_string(&path)?.trim().to_owned();
        fs::write(&path, usec.to_string())?;
        info!("Plane 2: CPU {cpu} resume latency limited to {usec} us (was {old})");
        Ok(Self { path, old })
    }
}

impl Drop for ResumeLatencyLimit {
    fn drop(&mut self) {
        if let Err(err) = fs::write(&self.path, &self.old) {
            warn!(
                "Plane 2: could not restore {} to {}: {err}",
                self.path.display(),
                self.old
            );
        }
    }
}

/// Runs the calling thread at `SCHED_FIFO` priority 1, so that host work sharing its CPU while
/// it sleeps never delays its wake-up.
pub fn set_realtime() -> io::Result<()> {
    let param = libc::sched_param { sched_priority: 1 };
    // SAFETY: `param` is valid for the call; 0 is the calling thread.
    if unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO, &raw const param) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Sets the calling thread's timer slack to 1 ns, so its sleeps end when asked.
pub fn set_min_timer_slack() -> io::Result<()> {
    // SAFETY: `PR_SET_TIMERSLACK` takes its value as an integer argument.
    if unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn an_empty_sleeper_sleeps_for_its_timeout() {
        let sleeper = EngineSleeper::new().unwrap();
        let start = Instant::now();
        assert!(!sleeper.sleep(2_000_000));
        assert!(start.elapsed().as_micros() >= 2_000);
    }
}
