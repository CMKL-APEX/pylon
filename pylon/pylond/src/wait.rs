// Copyright © 2026 CMKL-APEX
//
// SPDX-License-Identifier: Apache-2.0
//

//! How the adaptive engine sleeps between sweeps, and the settings that let it wake quickly
//! (`spec/11-adaptive-engine.md` §3.2, §3.9).

use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::{fs, io, ptr};

use log::{info, warn};

/// The `epoll` data of a descriptor that `EngineSleeper::drain` leaves alone: the caller
/// drains it.
const OTHER: u64 = u64::MAX;

/// What `EngineSleeper::drain` found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Drained {
    /// Doorbells (`eventfd`s added with `add`) it reset.
    pub doorbells: usize,
    /// Whether the descriptor added with `add_other` was readable.
    pub other: bool,
}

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

    /// Adds `fd`, an `eventfd`, to the set.
    pub fn add(&self, fd: BorrowedFd<'_>) -> io::Result<()> {
        self.add_with_data(fd, fd.as_raw_fd() as u64)
    }

    /// Adds `fd`, which `drain` reports but doesn't read: its owner drains it.
    pub fn add_other(&self, fd: BorrowedFd<'_>) -> io::Result<()> {
        self.add_with_data(fd, OTHER)
    }

    fn add_with_data(&self, fd: BorrowedFd<'_>, data: u64) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: data,
        };
        // SAFETY: `event` is valid for the call, and `fd` is open.
        let rc = unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                fd.as_raw_fd(),
                &raw mut event,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Removes `fd` from the set. The kernel already removed it if it was closed since.
    pub fn remove(&self, fd: RawFd) {
        // SAFETY: `EPOLL_CTL_DEL` ignores the event pointer, which may be null.
        unsafe {
            libc::epoll_ctl(
                self.epoll.as_raw_fd(),
                libc::EPOLL_CTL_DEL,
                fd,
                ptr::null_mut(),
            );
        }
    }

    /// Resets every readable `eventfd` in the set, and reports what was readable.
    pub fn drain(&self) -> Drained {
        const BATCH: usize = 64;
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; BATCH];
        let mut drained = Drained::default();
        loop {
            // SAFETY: `events` holds `BATCH` entries; a zero timeout doesn't block.
            let n = unsafe {
                libc::epoll_wait(self.epoll.as_raw_fd(), events.as_mut_ptr(), BATCH as i32, 0)
            };
            if n <= 0 {
                return drained;
            }
            for event in &events[..n as usize] {
                if event.u64 == OTHER {
                    drained.other = true;
                    continue;
                }
                drained.doorbells += 1;
                let mut count = 0u64;
                // SAFETY: the event's data is a descriptor in the set, and `count` is 8
                // writable bytes. A descriptor closed since only fails the read.
                unsafe {
                    libc::read(
                        event.u64 as RawFd,
                        (&raw mut count).cast::<libc::c_void>(),
                        size_of::<u64>(),
                    );
                }
            }
            if (n as usize) < BATCH {
                return drained;
            }
        }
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

/// `CLOCK_MONOTONIC` in nanoseconds: the clock of `bpf_ktime_get_ns`, which stamps
/// `scx_pylon`'s records.
pub fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is valid for the call; `CLOCK_MONOTONIC` always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
    (now.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(now.tv_nsec as u64)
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
    use std::os::fd::AsFd;
    use std::time::Instant;

    use super::*;

    #[test]
    fn a_rung_doorbell_ends_the_sleep_and_is_drained() {
        let sleeper = EngineSleeper::new().unwrap();
        let doorbell = crate::create_eventfd().unwrap();
        sleeper.add(doorbell.as_fd()).unwrap();
        assert!(!sleeper.sleep(1_000));
        crate::write_eventfd(doorbell.as_raw_fd()).unwrap();
        let start = Instant::now();
        assert!(sleeper.sleep(10_000_000_000));
        assert!(start.elapsed().as_secs() < 5);
        assert_eq!(
            sleeper.drain(),
            Drained {
                doorbells: 1,
                other: false
            }
        );
        assert!(!sleeper.sleep(1_000));
        sleeper.remove(doorbell.as_raw_fd());
        crate::write_eventfd(doorbell.as_raw_fd()).unwrap();
        assert!(!sleeper.sleep(1_000));
    }

    #[test]
    fn an_empty_sleeper_sleeps_for_its_timeout() {
        let sleeper = EngineSleeper::new().unwrap();
        let start = Instant::now();
        assert!(!sleeper.sleep(2_000_000));
        assert!(start.elapsed().as_micros() >= 2_000);
    }
}
