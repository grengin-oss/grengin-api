// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

#![cfg(target_os = "linux")]

use std::{
    io::ErrorKind,
    process::{Command, exit},
};

const CHILD_ENV: &str = "JS_SANDBOX_LOCKDOWN_CHILD";

// Locking down can't be undone, so the checks run in a process of their own.
#[test]
#[ignore = "entry point of the child process the test below starts"]
fn child_entry() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let other_thread = std::thread::spawn(move || {
        let _ = wait.recv();
        std::fs::read("/proc/self/environ").map_err(|e| e.kind())
    });
    js_sandbox::lockdown::lock_down().expect("lockdown");
    let _ = go.send(());

    let denied = Some(ErrorKind::PermissionDenied);
    let checks = [
        std::fs::read("/etc/passwd").err().map(|e| e.kind()) == denied,
        std::fs::read_dir("/").err().map(|e| e.kind()) == denied,
        std::net::TcpStream::connect("127.0.0.1:1")
            .err()
            .map(|e| e.kind())
            == denied,
        std::net::UdpSocket::bind("127.0.0.1:0")
            .err()
            .map(|e| e.kind())
            == denied,
        Command::new("/bin/true").spawn().is_err(),
        // SAFETY: signal 0 only asks whether the parent could be signalled.
        unsafe { libc::kill(libc::getppid(), 0) } == -1,
        // SAFETY: an anonymous mapping of one page that is never used.
        unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        } == libc::MAP_FAILED,
        other_thread.join().ok() == Some(Err(ErrorKind::PermissionDenied)),
    ];
    let failed = checks.iter().position(|ok| !ok);
    exit(failed.map_or(0, |check| 10 + check as i32));
}

#[test]
fn a_locked_down_process_reaches_no_files_network_or_other_processes() {
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["child_entry", "--exact", "--ignored", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .status()
        .unwrap();
    assert_eq!(
        status.code(),
        Some(0),
        "10 + the number of the failed check"
    );
}
