// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use serde::{Deserialize, Serialize};

use crate::child::{is_mime, sanitize_file_name};

/// One JSON object per line on the child's stdin.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ParentMessage {
    Run(RunRequest),
    Module { url: String, source: String },
    LoadError { url: String, message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRequest {
    pub code: String,
    pub limits: RunLimits,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct RunLimits {
    pub cpu_ms: u64,
    pub memory_bytes: usize,
    pub stack_bytes: usize,
    pub max_files: usize,
    pub max_file_bytes: usize,
    pub max_log_bytes: usize,
    pub max_result_bytes: usize,
    pub max_timers: usize,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            cpu_ms: 30_000,
            memory_bytes: 256 * 1024 * 1024,
            stack_bytes: 2 * 1024 * 1024,
            max_files: 10,
            max_file_bytes: 20 * 1024 * 1024,
            max_log_bytes: 64 * 1024,
            max_result_bytes: 256 * 1024,
            max_timers: 100_000,
        }
    }
}

/// One JSON object per line on the child's stdout.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ChildMessage {
    Load { url: String, importer: String },
    Done(RunReport),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildOutcome {
    Ok,
    ScriptError,
    TimedOut,
    OutOfMemory,
    LimitExceeded,
    PackageRefused,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReport {
    pub outcome: ChildOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ScriptError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    pub logs: Vec<LogLine>,
    pub logs_truncated: bool,
    pub files: Vec<OutputFile>,
    pub stats: RunStats,
}

/// What a log line costs besides its text, so empty lines can't pile up for free.
pub const LOG_LINE_BYTES: usize = 32;
// A cut result is JSON text inside JSON, so its quotes and backslashes are escaped once more.
const RESULT_OVERHEAD: usize = 128;
pub const MAX_ERROR_BYTES: usize = 8 * 1024;

impl RunReport {
    pub fn is_within(&self, limits: &RunLimits) -> bool {
        let sum = |sizes: &mut dyn Iterator<Item = usize>| sizes.fold(0, usize::saturating_add);
        let short = |text: &str| text.len() <= MAX_ERROR_BYTES;
        self.files.len() <= limits.max_files
            && self.files.iter().all(|f| {
                is_mime(&f.mime) && sanitize_file_name(&f.name).as_deref() == Some(&f.name)
            })
            && self.result.as_ref().is_none_or(|result| {
                result.to_string().len() <= 2 * limits.max_result_bytes + RESULT_OVERHEAD
            })
            && sum(&mut self.files.iter().map(|f| f.data_base64.len() / 4 * 3))
                <= limits.max_file_bytes + 3 * limits.max_files
            && sum(&mut self.logs.iter().map(|l| l.text.len() + LOG_LINE_BYTES))
                <= limits.max_log_bytes + LOG_LINE_BYTES
            && self
                .error
                .as_ref()
                .is_none_or(|e| short(&e.message) && e.stack.as_deref().is_none_or(short))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScriptError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Log,
    Info,
    Warn,
    Error,
    Debug,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    pub level: LogLevel,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputFile {
    pub name: String,
    pub mime: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct RunStats {
    pub run_ms: u64,
    pub memory_used_bytes: u64,
    pub timers_fired: usize,
}
