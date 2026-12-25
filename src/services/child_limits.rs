// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use tokio::{process::Command, sync::Semaphore};

use crate::services::system_metrics::memory_limit_bytes;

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

pub fn child_permits(memory_per_child: u64, max_children: u64) -> Semaphore {
    Semaphore::new(concurrent_children(
        memory_limit_bytes(),
        memory_per_child,
        max_children,
    ))
}

fn concurrent_children(memory: Option<u64>, per_child: u64, max: u64) -> usize {
    let children = memory.map_or(max, |bytes| bytes / per_child);
    usize::try_from(children.clamp(1, max)).unwrap_or(1)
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

    #[test]
    fn children_share_the_memory_of_the_instance() {
        const MIB: u64 = 1024 * 1024;
        for (memory, children) in [
            (Some(256 * MIB), 1),
            (Some(512 * MIB), 1),
            (Some(1024 * MIB), 2),
            (Some(u64::MAX), 4),
            (None, 4),
        ] {
            assert_eq!(concurrent_children(memory, 512 * MIB, 4), children);
        }
    }
}
