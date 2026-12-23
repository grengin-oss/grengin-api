// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use base64::Engine;
use js_sandbox::{
    ENGINE_THREAD_STACK, ModuleHost,
    protocol::{ChildOutcome, RunLimits, RunReport},
    run,
};

#[derive(Default)]
struct MapHost {
    modules: HashMap<String, String>,
    requests: Vec<(String, String)>,
}

impl ModuleHost for MapHost {
    fn fetch(&mut self, url: &str, importer: &str) -> Result<String, String> {
        self.requests.push((url.to_owned(), importer.to_owned()));
        self.modules
            .get(url)
            .cloned()
            .ok_or_else(|| format!("{url} is not available"))
    }
}

/// Runs on a thread with the engine's stack, as `child_main` does.
fn on_engine_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(ENGINE_THREAD_STACK)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

fn run_code(code: &str) -> RunReport {
    run_limited(code, RunLimits::default())
}

fn run_limited(code: &str, limits: RunLimits) -> RunReport {
    let code = code.to_owned();
    on_engine_stack(move || run(&code, limits, Rc::new(RefCell::new(MapHost::default()))))
}

fn file_bytes(report: &RunReport, name: &str) -> Vec<u8> {
    let file = report.files.iter().find(|f| f.name == name).expect(name);
    base64::engine::general_purpose::STANDARD
        .decode(&file.data_base64)
        .unwrap()
}

#[test]
fn a_module_logs_returns_and_writes_files() {
    let report = run_code(
        r#"
        console.log("hello", { a: 1 });
        console.error(new Error("careful"));
        grengin.writeFile("notes.txt", "héllo");
        grengin.writeFile("raw.bin", new Uint8Array([1, 2, 3]));
        grengin.writeFile("blob.csv", new Blob(["a,b\n", new TextEncoder().encode("1,2")]));
        export default { sum: [1, 2, 3].reduce((a, b) => a + b) };
        "#,
    );
    assert_eq!(report.outcome, ChildOutcome::Ok, "{report:?}");
    assert_eq!(report.result, Some(serde_json::json!({ "sum": 6 })));
    assert_eq!(report.logs[0].text, "hello {\"a\":1}");
    assert!(report.logs[1].text.contains("careful"));
    assert_eq!(file_bytes(&report, "notes.txt"), "héllo".as_bytes());
    assert_eq!(file_bytes(&report, "raw.bin"), vec![1, 2, 3]);
    assert_eq!(file_bytes(&report, "blob.csv"), b"a,b\n1,2");
    let csv = report.files.iter().find(|f| f.name == "blob.csv").unwrap();
    assert_eq!(csv.mime, "text/csv");
}

#[test]
fn shims_behave_like_the_web_platform() {
    let report = run_code(
        r#"
        const order = [];
        setTimeout(() => order.push("t20"), 20);
        setTimeout(() => order.push("t0"), 0);
        queueMicrotask(() => order.push("micro"));
        await new Promise((resolve) => setTimeout(resolve, 50));
        const bytes = new TextEncoder().encode("€");
        const random = crypto.getRandomValues(new Uint8Array(8));
        const text = await new Blob(["ab", "c"]).text();
        export default {
            order,
            bytes: Array.from(bytes),
            decoded: new TextDecoder().decode(bytes),
            randomLength: random.length,
            uuid: /^[0-9a-f-]{36}$/.test(crypto.randomUUID()),
            text,
            b64: btoa("hi"),
            latin: new TextDecoder("ascii").decode(new Uint8Array([72, 0xe9, 0x80])),
            utf16: new TextDecoder("utf-16le").decode(new Uint8Array([104, 0, 105, 0])),
            clone: (() => {
                const a = { d: new Date(0), m: new Map([[1, [2]]]), u: new Uint8Array([9]) };
                a.self = a;
                const b = structuredClone(a);
                return [b !== a, b.self === b, b.d.getTime(), b.m.get(1)[0], b.u[0], b.m !== a.m];
            })(),
        };
        "#,
    );
    assert_eq!(report.outcome, ChildOutcome::Ok, "{report:?}");
    assert_eq!(
        report.result,
        Some(serde_json::json!({
            "order": ["micro", "t0", "t20"],
            "bytes": [226, 130, 172],
            "decoded": "€",
            "randomLength": 8,
            "uuid": true,
            "text": "abc",
            "b64": "aGk=",
            "latin": "Hé€",
            "utf16": "hi",
            "clone": [true, true, 0, 2, 9, true],
        }))
    );
}

#[test]
fn the_sandbox_exposes_no_host_io() {
    let report = run_code(
        r#"
        export default [typeof require, typeof process, typeof fetch, typeof std, typeof os,
                        typeof XMLHttpRequest, typeof __host, typeof Buffer];
        "#,
    );
    assert_eq!(report.outcome, ChildOutcome::Ok, "{report:?}");
    assert_eq!(report.result, Some(serde_json::json!(vec!["undefined"; 8])));
}

#[test]
fn imports_are_served_by_the_host_and_relative_imports_resolve_on_the_cdn() {
    let mut host = MapHost::default();
    host.modules.insert(
        "https://cdn.jsdelivr.net/npm/demo@1.0.0/+esm".into(),
        r#"import { twice } from "/npm/dep@2.0.0/+esm"; export const four = twice(2);"#.into(),
    );
    host.modules.insert(
        "https://cdn.jsdelivr.net/npm/dep@2.0.0/+esm".into(),
        "export const twice = (n) => n * 2;".into(),
    );
    let (report, requests) = on_engine_stack(move || {
        let host = Rc::new(RefCell::new(host));
        let report = run(
            r#"import { four } from "npm:demo@1.0.0"; export default four;"#,
            RunLimits::default(),
            host.clone(),
        );
        let requests = host.borrow().requests.clone();
        (report, requests)
    });
    assert_eq!(report.outcome, ChildOutcome::Ok, "{report:?}");
    assert_eq!(report.result, Some(serde_json::json!(4)));
    assert_eq!(requests[0].1, "grengin:main");
    assert_eq!(
        requests[1].1,
        "https://cdn.jsdelivr.net/npm/demo@1.0.0/+esm"
    );
}

#[test]
fn unpinned_or_foreign_imports_are_refused_before_any_fetch() {
    for code in [
        r#"import x from "docx";"#,
        r#"import x from "npm:docx";"#,
        r#"import x from "https://evil.example/x@1.0.0/x.js";"#,
        r#"const m = await import("npm:docx@latest");"#,
    ] {
        let report = run_code(code);
        assert_eq!(
            report.outcome,
            ChildOutcome::PackageRefused,
            "{code}: {report:?}"
        );
        assert!(report.error.unwrap().message.contains("npm:"), "{code}");
    }
}

#[test]
fn a_busy_loop_is_interrupted_at_the_cpu_deadline() {
    let report = run_limited(
        "while (true) {}",
        RunLimits {
            cpu_ms: 300,
            ..RunLimits::default()
        },
    );
    assert_eq!(report.outcome, ChildOutcome::TimedOut, "{report:?}");
}

#[test]
fn memory_exhaustion_is_reported_not_fatal() {
    let report = run_limited(
        "const parts = []; while (true) parts.push('x'.repeat(1 << 20) + parts.length);",
        RunLimits {
            memory_bytes: 32 * 1024 * 1024,
            ..RunLimits::default()
        },
    );
    assert_eq!(report.outcome, ChildOutcome::OutOfMemory, "{report:?}");
}

#[test]
fn deep_recursion_is_a_script_error() {
    let report = run_code("const f = (n) => f(n + 1) + 1; f(0);");
    assert_eq!(report.outcome, ChildOutcome::ScriptError, "{report:?}");
}

#[test]
fn file_limits_end_the_run_as_limit_exceeded() {
    let report = run_limited(
        "for (let i = 0; i < 5; i++) grengin.writeFile(`f${i}.txt`, 'x');",
        RunLimits {
            max_files: 3,
            ..RunLimits::default()
        },
    );
    assert_eq!(report.outcome, ChildOutcome::LimitExceeded, "{report:?}");
    assert_eq!(report.files.len(), 3);
}

#[test]
fn caught_limit_errors_still_count_as_limit_exceeded() {
    let report = run_limited(
        "for (let i = 0; i < 5; i++) { try { grengin.writeFile(`f${i}.txt`, 'x'); } catch {} }",
        RunLimits {
            max_files: 3,
            ..RunLimits::default()
        },
    );
    assert_eq!(report.outcome, ChildOutcome::LimitExceeded, "{report:?}");
}

#[test]
fn a_promise_that_never_settles_is_reported() {
    let report = run_code("await new Promise(() => {});");
    assert_eq!(report.outcome, ChildOutcome::ScriptError, "{report:?}");
    assert!(report.error.unwrap().message.contains("never settles"));
}

#[test]
fn an_endless_interval_stops_at_the_timer_cap() {
    let report = run_limited(
        "setInterval(() => {}, 10); await new Promise(() => {});",
        RunLimits {
            max_timers: 50,
            ..RunLimits::default()
        },
    );
    assert_eq!(report.outcome, ChildOutcome::LimitExceeded, "{report:?}");
    assert_eq!(report.stats.timers_fired, 50);
}

#[test]
fn syntax_errors_and_thrown_values_are_reported() {
    let report = run_code("export default (;");
    assert_eq!(report.outcome, ChildOutcome::ScriptError);
    let report = run_code("throw { code: 7 };");
    assert_eq!(report.outcome, ChildOutcome::ScriptError);
    assert!(report.error.unwrap().message.contains("\"code\":7"));
}

#[test]
fn waiting_for_a_package_does_not_use_up_the_run_time() {
    struct SlowHost;
    impl ModuleHost for SlowHost {
        fn fetch(&mut self, _url: &str, _importer: &str) -> Result<String, String> {
            std::thread::sleep(std::time::Duration::from_millis(600));
            Ok("export const x = 1;".into())
        }
    }
    let limits = RunLimits {
        cpu_ms: 400,
        ..RunLimits::default()
    };
    let slow = |code: &'static str| {
        on_engine_stack(move || run(code, limits, Rc::new(RefCell::new(SlowHost))))
    };
    let report = slow(
        "import { x } from 'npm:demo@1.0.0'; let n = 0; for (let i = 0; i < 1e5; i++) n += x; export default n;",
    );
    assert_eq!(report.outcome, ChildOutcome::Ok, "{:?}", report.error);
    let report = slow("import 'npm:demo@1.0.0'; while (true) {}");
    assert_eq!(report.outcome, ChildOutcome::TimedOut);
    assert!(report.error.unwrap().message.contains("ran for more than"));
}

#[test]
fn a_very_deep_result_comes_back_as_text() {
    let report = run_code("let a = 1; for (let i = 0; i < 110; i++) a = [a]; export default a;");
    assert_eq!(report.outcome, ChildOutcome::Ok, "{:?}", report.error);
    let result = report.result.unwrap();
    assert_eq!(result["truncated"], true);
    assert!(result["text"].as_str().unwrap().starts_with("[[["));
}

#[test]
fn half_an_emoji_becomes_the_replacement_character() {
    let report = run_code(
        r#"
        const half = "😀".slice(0, 1);
        console.log("cut " + half);
        grengin.writeFile("a.txt", half);
        export default new TextEncoder().encode(half).length;
        "#,
    );
    assert_eq!(report.outcome, ChildOutcome::Ok, "{:?}", report.error);
    assert_eq!(report.logs[0].text, "cut \u{fffd}");
    assert_eq!(file_bytes(&report, "a.txt"), "\u{fffd}".as_bytes());
    assert_eq!(report.result, Some(serde_json::json!(3)));
}

#[test]
fn work_that_was_not_awaited_still_finishes() {
    let report = run_code(
        r#"
        async function main() {
            await new Promise((done) => setTimeout(done, 50));
            grengin.writeFile("late.txt", "done");
        }
        setInterval(() => {}, 10);
        main();
        "#,
    );
    assert_eq!(report.outcome, ChildOutcome::Ok, "{:?}", report.error);
    assert_eq!(file_bytes(&report, "late.txt"), b"done");
}

#[test]
fn an_error_nobody_caught_fails_the_run_but_a_caught_one_does_not() {
    let report = run_code("async function main() { await null; throw new Error('lost'); } main();");
    assert_eq!(report.outcome, ChildOutcome::ScriptError);
    let error = report.error.unwrap();
    assert_eq!(error.message, "lost");
    assert!(error.stack.unwrap().contains("grengin:main"));

    let report = run_code(
        r#"
        const failing = Promise.reject(new Error("handled later"));
        await null;
        await failing.catch(() => {});
        Promise.reject({ get x() { Promise.reject(1).catch(() => {}); return 1; } }).catch(() => {});
        await import("npm:missing@1.0.0").catch(() => {});
        "#,
    );
    assert_eq!(report.outcome, ChildOutcome::Ok, "{:?}", report.error);
}

#[test]
fn errors_and_empty_log_lines_stay_small() {
    let report = run_code(
        "for (let i = 0; i < 1e5; i++) console.log(''); throw new Error('é'.repeat(1e6));",
    );
    let limits = RunLimits::default();
    assert!(report.is_within(&limits));
    assert!(report.logs_truncated);
    assert!(report.logs.len() < 3000, "{}", report.logs.len());
    assert!(report.error.unwrap().message.len() <= 8 * 1024);

    let mut subverted = run_code("grengin.writeFile('a.txt', 'x')");
    assert!(subverted.is_within(&limits));
    let file = subverted.files[0].clone();
    subverted.files = vec![file; 11];
    assert!(!subverted.is_within(&limits));
}

#[test]
fn a_replaced_promise_global_does_not_keep_the_run_going() {
    let limits = RunLimits {
        cpu_ms: 2_000,
        ..RunLimits::default()
    };
    for (code, value) in [
        (
            "const P = Promise; globalThis.Promise = function () { return P.resolve(); }; export default 1;",
            1,
        ),
        ("globalThis.Promise = null; export default 2;", 2),
    ] {
        let report = run_limited(code, limits);
        assert_eq!(report.outcome, ChildOutcome::Ok, "{:?}", report.error);
        assert_eq!(report.result, Some(value.into()));
        assert!(report.stats.run_ms < 1_000);
    }
}

#[test]
fn queued_microtasks_report_their_errors_and_timeouts() {
    let limits = RunLimits {
        cpu_ms: 300,
        ..RunLimits::default()
    };
    let thrown = run_limited(
        "queueMicrotask(() => { throw new Error('boom'); }); export default 1;",
        limits,
    );
    assert_eq!(thrown.outcome, ChildOutcome::ScriptError);
    assert_eq!(thrown.error.unwrap().message, "boom");
    let endless = run_limited(
        "queueMicrotask(() => { while (true) {} }); export default 1;",
        limits,
    );
    assert_eq!(endless.outcome, ChildOutcome::TimedOut);
    let order = run_code(
        "const seen = []; Promise.resolve().then(() => seen.push(1)); queueMicrotask(() => seen.push(2)); Promise.resolve().then(() => seen.push(3)); await null; await null; export default seen;",
    );
    assert_eq!(order.result, Some(serde_json::json!([1, 2, 3])));
    assert_eq!(
        run_code("queueMicrotask(1);").outcome,
        ChildOutcome::ScriptError
    );
}

#[test]
fn a_result_that_never_serializes_times_out() {
    let limits = RunLimits {
        cpu_ms: 300,
        ..RunLimits::default()
    };
    let report = run_limited("export default { toJSON() { while (true) {} } };", limits);
    assert_eq!(report.outcome, ChildOutcome::TimedOut);
}

#[test]
fn a_result_json_cannot_hold_is_explained_and_keeps_the_files() {
    let report =
        run_code("grengin.writeFile('a.txt', 'hi'); const a = {}; a.self = a; export default a;");
    assert_eq!(report.outcome, ChildOutcome::Ok);
    assert_eq!(report.result, None);
    assert_eq!(report.files.len(), 1);
    assert!(
        report.logs[0].text.contains("circular"),
        "{:?}",
        report.logs
    );
}

#[test]
fn encode_into_reports_what_fits() {
    let report = run_code(
        "const e = new TextEncoder(); const b = new Uint8Array(4); const r = e.encodeInto('aé😀', b); export default [r.read, r.written, Array.from(b)];",
    );
    assert_eq!(
        report.result,
        Some(serde_json::json!([2, 3, [97, 195, 169, 0]]))
    );
}
