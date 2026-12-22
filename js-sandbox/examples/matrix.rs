// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

//! Package-matrix harness for the experiment report: runs one case file through the engine
//! with modules fetched by `curl` into a disk cache, writes the case's files, and prints one
//! JSON line with the outcome, timings, module stats and peak RSS. Dev-only.

use std::{cell::RefCell, path::PathBuf, process::Command, rc::Rc, time::Instant};

use base64::Engine;
use js_sandbox::{ENGINE_THREAD_STACK, ModuleHost, protocol::RunLimits, run};

struct CurlHost {
    cache: PathBuf,
    modules: Vec<serde_json::Value>,
    fetch_ms: u128,
}

impl ModuleHost for CurlHost {
    fn fetch(&mut self, url: &str, importer: &str) -> Result<String, String> {
        js_sandbox::resolve::check_url(url, importer)?;
        let key: String = url
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let path = self.cache.join(key);
        let cached = path.exists();
        if !cached {
            let started = Instant::now();
            let status = Command::new("curl")
                .args([
                    "-sSf",
                    "--max-time",
                    "30",
                    "--max-filesize",
                    "5242880",
                    "-o",
                ])
                .arg(&path)
                .arg(url)
                .status()
                .map_err(|e| e.to_string())?;
            self.fetch_ms += started.elapsed().as_millis();
            if !status.success() {
                let _ = std::fs::remove_file(&path);
                return Err(format!("fetching {url} failed ({status})"));
            }
        }
        let source = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        self.modules
            .push(serde_json::json!({ "url": url, "bytes": source.len(), "cached": cached }));
        Ok(source)
    }
}

fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (case, cache, out) = (
        PathBuf::from(args.next().expect("case")),
        PathBuf::from(args.next().expect("cache dir")),
        PathBuf::from(args.next().expect("out dir")),
    );
    let code = std::fs::read_to_string(&case).expect("case file");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let line = std::thread::Builder::new()
        .stack_size(ENGINE_THREAD_STACK)
        .spawn(move || {
            let host = Rc::new(RefCell::new(CurlHost { cache, modules: Vec::new(), fetch_ms: 0 }));
            let started = Instant::now();
            let report = run(&code, RunLimits::default(), host.clone());
            let wall_ms = started.elapsed().as_millis();
            let mut files = Vec::new();
            for file in &report.files {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&file.data_base64)
                    .unwrap();
                std::fs::write(out.join(&file.name), &bytes).unwrap();
                files.push(serde_json::json!({ "name": file.name, "mime": file.mime, "bytes": bytes.len() }));
            }
            let host = host.borrow();
            serde_json::json!({
                "case": case.file_stem().unwrap().to_string_lossy(),
                "outcome": report.outcome,
                "error": report.error,
                "result": report.result,
                "logs": report.logs,
                "files": files,
                "wall_ms": wall_ms,
                "fetch_ms": host.fetch_ms,
                "run_ms_excl_fetch": wall_ms.saturating_sub(host.fetch_ms),
                "js_memory_bytes": report.stats.memory_used_bytes,
                "timers_fired": report.stats.timers_fired,
                "modules": host.modules.len(),
                "module_bytes": host.modules.iter().map(|m| m["bytes"].as_u64().unwrap_or(0)).sum::<u64>(),
                "modules_cached": host.modules.iter().all(|m| m["cached"] == true),
                "peak_rss_kib": peak_rss_kib(),
            })
        })
        .unwrap()
        .join()
        .unwrap();
    println!("{line}");
}
