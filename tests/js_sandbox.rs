// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

//! Runs the real API binary as a sandbox child, so its system-call filter is tested as shipped.

use std::{
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
};

use js_sandbox::{
    CHILD_FLAG,
    protocol::{ChildMessage, ChildOutcome, ParentMessage, RunLimits, RunReport, RunRequest},
};

fn run(code: &str, limits: RunLimits) -> RunReport {
    let mut child = Command::new(env!("CARGO_BIN_EXE_grengin-api"))
        .arg(CHILD_FLAG)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut send = |message: &ParentMessage| {
        serde_json::to_writer(&mut stdin, message).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    };
    send(&ParentMessage::Run(RunRequest {
        code: code.into(),
        limits,
    }));
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        match serde_json::from_str(&line.unwrap()).unwrap() {
            ChildMessage::Load { url, .. } => send(&ParentMessage::Module {
                url,
                source: "export const double = (n) => n * 2;".into(),
            }),
            ChildMessage::Done(report) => {
                assert!(child.wait().unwrap().success());
                return report;
            }
        }
    }
    panic!("the child ended without a report: {:?}", child.wait());
}

#[test]
fn a_locked_down_child_runs_code_loads_packages_and_writes_files() {
    let report = run(
        r#"
        import { double } from "npm:demo@1.0.0";
        const id = crypto.randomUUID();
        const big = new Uint8Array(20 * 1024 * 1024 - 100).fill(65);
        grengin.writeFile("big.bin", big);
        grengin.writeFile("a.txt", "hi");
        await new Promise((done) => setTimeout(done, 1000));
        console.log(id, new Date(0).toString(), double(2));
        "#,
        RunLimits::default(),
    );
    assert_eq!(report.outcome, ChildOutcome::Ok, "{:?}", report.error);
    assert_eq!(report.files.len(), 2);

    let report = run(
        "import { double } from 'npm:demo@1.0.0'; export default double(21);",
        RunLimits::default(),
    );
    assert_eq!(report.result, Some(serde_json::json!(42)));
}

#[test]
fn a_locked_down_child_reports_its_limits() {
    let limits = RunLimits {
        cpu_ms: 500,
        memory_bytes: 64 * 1024 * 1024,
        ..RunLimits::default()
    };
    for (code, outcome) in [
        ("while (true) {}", ChildOutcome::TimedOut),
        (
            "const a = []; while (true) a.push(new Uint8Array(1 << 22));",
            ChildOutcome::OutOfMemory,
        ),
        ("const f = () => f() + 1; f();", ChildOutcome::ScriptError),
        (
            "console.log('\\ud800', '\\0'); export default '\\ud800';",
            ChildOutcome::Ok,
        ),
    ] {
        let report = run(code, limits);
        assert_eq!(report.outcome, outcome, "{code}: {:?}", report.error);
    }
}
