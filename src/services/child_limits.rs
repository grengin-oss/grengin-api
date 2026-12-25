// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use tokio::{
    process::Command,
    sync::{Semaphore, SemaphorePermit},
};

use crate::services::memory_budget::{self, Reservation};

// A child at its limits, with the API's own copies of what goes in and comes out.
pub const MEMORY_PER_CHILD: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy)]
pub struct ChildLimits {
    pub address_space_bytes: u64,
    pub cpu_seconds: u64,
    pub open_files: u64,
}

impl ChildLimits {
    pub fn apply_to(self, command: &mut Command) {
        // SAFETY: only async-signal-safe calls run between fork and exec.
        unsafe {
            command.pre_exec(move || self.apply());
        }
    }

    fn apply(self) -> std::io::Result<()> {
        prefer_child_for_oom_kill();
        for (resource, value) in [
            (libc::RLIMIT_AS, self.address_space_bytes),
            (libc::RLIMIT_CPU, self.cpu_seconds),
            (libc::RLIMIT_FSIZE, 0),
            (libc::RLIMIT_NOFILE, self.open_files),
            (libc::RLIMIT_CORE, 0),
        ] {
            let mut current = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: getrlimit only writes the struct passed by reference.
            if unsafe { libc::getrlimit(resource, &mut current) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Raising a hard limit the host already lowered is refused, so its limit is kept.
            // At the hard CPU limit the kernel sends SIGKILL; the soft one's SIGXCPU says why it ended.
            let hard = value + libc::rlim_t::from(resource == libc::RLIMIT_CPU);
            let limit = libc::rlimit {
                rlim_cur: value.min(current.rlim_max),
                rlim_max: hard.min(current.rlim_max),
            };
            // SAFETY: setrlimit only reads the struct passed by reference.
            if unsafe { libc::setrlimit(resource, &limit) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

// The child shares the API container's memory cap; when that cap is hit, the kernel must kill
// the child, not the API. Best effort: a refused write leaves the default score.
fn prefer_child_for_oom_kill() {
    // SAFETY: open, write and close are async-signal-safe and touch only this process's own file.
    unsafe {
        let fd = libc::open(
            c"/proc/self/oom_score_adj".as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC,
        );
        if fd >= 0 {
            libc::write(fd, b"1000".as_ptr().cast(), 4);
            libc::close(fd);
        }
    }
}

// Caps one kind of child, so neither kind holds every slot of a large server. The memory is shared
// by all kinds: separate shares would each count the same free memory.
pub struct ChildSlots(Semaphore);

pub struct ChildSlot<'a> {
    _kind: SemaphorePermit<'a>,
    _memory: Reservation<'static>,
}

impl ChildSlots {
    pub const fn new(max_children: usize) -> Self {
        Self(Semaphore::const_new(max_children))
    }

    pub async fn acquire(&self) -> ChildSlot<'_> {
        ChildSlot {
            _kind: self
                .0
                .acquire()
                .await
                .expect("child slots are never closed"),
            _memory: memory_budget::children().reserve(MEMORY_PER_CHILD).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stricter_host_limit_is_kept() {
        let mut command = Command::new("sh");
        command.args(["-c", "ulimit -Ht; ulimit -St; ulimit -Hn"]);
        // SAFETY: setrlimit is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                let strict = libc::rlimit {
                    rlim_cur: 20,
                    rlim_max: 20,
                };
                match libc::setrlimit(libc::RLIMIT_CPU, &strict) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            });
        }
        ChildLimits {
            address_space_bytes: 1024 * 1024 * 1024,
            cpu_seconds: 35,
            open_files: 16,
        }
        .apply_to(&mut command);
        let output = command.output().await.expect("the child starts");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "20\n20\n16\n");
    }
}
