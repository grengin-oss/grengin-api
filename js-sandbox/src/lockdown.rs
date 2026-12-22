// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

//! Leaves the child only the system calls the engine needs. The child runs as the same user as
//! the API, so without this an engine bug would reach the API's files, environment and network.

use std::io;

/// Exit code of a child that could not lock itself down; it has run no code.
pub const LOCKDOWN_FAILED: i32 = 5;

#[cfg(not(target_os = "linux"))]
pub fn lock_down() -> io::Result<()> {
    Ok(())
}

/// Applies to every thread of the process and can't be undone. A refused call returns EPERM.
#[cfg(target_os = "linux")]
pub fn lock_down() -> io::Result<()> {
    let mut program = filter();
    let program = libc::sock_fprog {
        len: u16::try_from(program.len()).map_err(io::Error::other)?,
        filter: program.as_mut_ptr(),
    };
    // SAFETY: prctl takes plain integers here; seccomp only reads `program`, which outlives it.
    let applied = unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_TSYNC,
            &raw const program,
        )
    };
    match applied {
        0 => Ok(()),
        -1 => Err(io::Error::last_os_error()),
        thread => Err(io::Error::other(format!(
            "thread {thread} could not be locked down"
        ))),
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const AUDIT_ARCH: u32 = 0xC000_00B7;

#[cfg(target_os = "linux")]
const ALLOWED: [libc::c_long; 28] = [
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_readv,
    libc::SYS_writev,
    libc::SYS_close,
    libc::SYS_munmap,
    libc::SYS_mremap,
    libc::SYS_madvise,
    libc::SYS_brk,
    libc::SYS_futex,
    libc::SYS_exit,
    libc::SYS_exit_group,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_sigaltstack,
    libc::SYS_clock_gettime,
    libc::SYS_clock_nanosleep,
    libc::SYS_nanosleep,
    libc::SYS_gettimeofday,
    libc::SYS_getrandom,
    libc::SYS_sched_yield,
    libc::SYS_sched_getaffinity,
    libc::SYS_getpid,
    libc::SYS_gettid,
    libc::SYS_restart_syscall,
    libc::SYS_set_robust_list,
    libc::SYS_rseq,
];

#[cfg(target_os = "linux")]
fn filter() -> Vec<libc::sock_filter> {
    const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const EQUALS: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const ANY_BIT: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
    const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    // Offsets in struct seccomp_data; the low half of an argument comes first (little endian).
    const NUMBER: u32 = 0;
    const ARCH: u32 = 4;
    const THIRD_ARGUMENT: u32 = 16 + 2 * 8;

    let op = |code, k, jt, jf| libc::sock_filter { code, jt, jf, k };
    let allow = op(RETURN, libc::SECCOMP_RET_ALLOW, 0, 0);
    let refuse = op(RETURN, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32, 0, 0);
    let mut program = vec![
        op(LOAD, ARCH, 0, 0),
        op(EQUALS, AUDIT_ARCH, 1, 0),
        op(RETURN, libc::SECCOMP_RET_KILL_PROCESS, 0, 0),
        op(LOAD, NUMBER, 0, 0),
    ];
    for number in ALLOWED {
        program.extend([op(EQUALS, number as u32, 0, 1), allow]);
    }
    // Memory may be mapped, but never as executable.
    program.extend([
        op(EQUALS, libc::SYS_mmap as u32, 2, 0),
        op(EQUALS, libc::SYS_mprotect as u32, 1, 0),
        refuse,
        op(LOAD, THIRD_ARGUMENT, 0, 0),
        op(ANY_BIT, libc::PROT_EXEC as u32, 0, 1),
        refuse,
        allow,
    ]);
    program
}
