// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, BufRead, Write},
    rc::Rc,
    time::{Duration, Instant},
};

use base64::Engine;
use rquickjs::{
    Context, Ctx, Error, Exception, Function, Module, Object, Promise, Runtime, TypedArray, Value,
    loader::{ImportAttributes, Loader, Resolver},
    module::Declared,
};

use crate::{
    lockdown::{LOCKDOWN_FAILED, lock_down},
    protocol::{
        ChildMessage, ChildOutcome, LOG_LINE_BYTES, LogLevel, LogLine, MAX_ERROR_BYTES, OutputFile,
        ParentMessage, RunLimits, RunReport, RunStats, ScriptError,
    },
    resolve::{MAIN_MODULE, check_url, resolve_specifier},
};

const PRELUDE: &str = include_str!("prelude.js");
const MAX_FILE_NAME: usize = 120;
// serde_json stops at 128 levels, and the result is nested again in the report and the message.
const MAX_RESULT_DEPTH: usize = 100;
const MAX_REJECTIONS: usize = 100;

/// Where the loader gets module source. The child asks its parent over stdio; tests use a map.
pub trait ModuleHost {
    fn fetch(&mut self, url: &str, importer: &str) -> Result<String, String>;
}

struct Io {
    input: io::StdinLock<'static>,
    output: io::StdoutLock<'static>,
}

impl Io {
    fn send(&mut self, message: &ChildMessage) -> io::Result<()> {
        serde_json::to_writer(&mut self.output, message)?;
        self.output.write_all(b"\n")?;
        self.output.flush()
    }

    fn receive(&mut self) -> io::Result<ParentMessage> {
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        serde_json::from_str(&line).map_err(io::Error::other)
    }
}

impl ModuleHost for Io {
    fn fetch(&mut self, url: &str, importer: &str) -> Result<String, String> {
        self.send(&ChildMessage::Load {
            url: url.to_owned(),
            importer: importer.to_owned(),
        })
        .map_err(|e| e.to_string())?;
        match self.receive() {
            Ok(ParentMessage::Module { url: got, source }) if got == url => Ok(source),
            Ok(ParentMessage::LoadError { message, .. }) => Err(message),
            _ => Err("the host did not return the module".into()),
        }
    }
}

#[derive(Default)]
struct Shared {
    logs: Vec<LogLine>,
    log_bytes: usize,
    logs_truncated: bool,
    files: Vec<OutputFile>,
    file_bytes: usize,
    limit_hit: Option<String>,
    refused: Option<String>,
    importers: HashMap<String, String>,
}

struct HostResolver(Rc<RefCell<Shared>>);

impl Resolver for HostResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let resolved =
            resolve_specifier(base, name).and_then(|url| check_url(&url, base).map(|()| url));
        let mut shared = self.0.borrow_mut();
        match resolved {
            Ok(url) => {
                shared
                    .importers
                    .entry(url.clone())
                    .or_insert_with(|| base.to_owned());
                Ok(url)
            }
            Err(message) => {
                shared.refused.get_or_insert(message.clone());
                Err(Error::new_resolving_message(base, name, message))
            }
        }
    }
}

struct HostLoader {
    shared: Rc<RefCell<Shared>>,
    host: Rc<RefCell<dyn ModuleHost>>,
    downloading: Rc<Cell<Duration>>,
}

impl Loader for HostLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let importer = self
            .shared
            .borrow()
            .importers
            .get(name)
            .cloned()
            .unwrap_or_default();
        let asked = Instant::now();
        let fetched = self.host.borrow_mut().fetch(name, &importer);
        self.downloading
            .set(self.downloading.get() + asked.elapsed());
        match fetched {
            Ok(source) => Module::declare(ctx.clone(), name, source),
            Err(message) => {
                self.shared
                    .borrow_mut()
                    .refused
                    .get_or_insert(message.clone());
                Err(Error::new_loading_message(name, message))
            }
        }
    }
}

/// Native stack for the engine thread. QuickJS's own stack limit (`stack_bytes`) must stay well
/// below it, so deep recursion becomes a JS `RangeError` instead of overflowing the process.
pub const ENGINE_THREAD_STACK: usize = 32 * 1024 * 1024;

/// Entry point of `grengin-api --js-sandbox`: reads one run request, runs it, reports, exits.
pub fn child_main() -> i32 {
    std::thread::Builder::new()
        .name("js-sandbox".into())
        .stack_size(ENGINE_THREAD_STACK)
        .spawn(serve_one_run)
        .ok()
        .and_then(|engine| engine.join().ok())
        .unwrap_or(4)
}

fn serve_one_run() -> i32 {
    if let Err(error) = lock_down() {
        eprintln!("sandbox lockdown failed: {error}");
        return LOCKDOWN_FAILED;
    }
    let io = Rc::new(RefCell::new(Io {
        input: io::stdin().lock(),
        output: io::stdout().lock(),
    }));
    let request = match io.borrow_mut().receive() {
        Ok(ParentMessage::Run(request)) => request,
        _ => return 2,
    };
    let report = run(&request.code, request.limits, io.clone());
    match io.borrow_mut().send(&ChildMessage::Done(report)) {
        Ok(()) => 0,
        Err(_) => 3,
    }
}

/// Runs one module to completion on the calling thread, which needs a stack of
/// `ENGINE_THREAD_STACK`. Public so tests and benchmarks can drive the engine in-process;
/// production always goes through `child_main` in a separate process.
pub fn run(code: &str, limits: RunLimits, host: Rc<RefCell<dyn ModuleHost>>) -> RunReport {
    let started = Instant::now();
    let shared = Rc::new(RefCell::new(Shared::default()));
    let interrupted = Rc::new(Cell::new(false));
    let timers_fired = Rc::new(Cell::new(0usize));

    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => return failed(ChildOutcome::ScriptError, e.to_string(), started),
    };
    runtime.set_memory_limit(limits.memory_bytes);
    runtime.set_max_stack_size(limits.stack_bytes);
    // Waiting for a package isn't the code's time; the parent's wall limit covers downloads.
    let downloading = Rc::new(Cell::new(Duration::ZERO));
    let waited = downloading.clone();
    let budget = Duration::from_millis(limits.cpu_ms);
    let flag = interrupted.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        let late = started.elapsed().saturating_sub(waited.get()) >= budget;
        if late {
            flag.set(true);
        }
        late
    })));
    runtime.set_loader(
        HostResolver(shared.clone()),
        HostLoader {
            shared: shared.clone(),
            host,
            downloading,
        },
    );
    let rejections: Rc<RefCell<Vec<(u64, ScriptError)>>> = Rc::default();
    let unhandled = rejections.clone();
    runtime.set_host_promise_rejection_tracker(Some(Box::new(
        move |ctx, promise, reason, is_handled| {
            let id = identity(&promise);
            // Read before borrowing: it can run the code's own getters, which can reject again.
            let error = (!is_handled).then(|| thrown(&ctx, reason));
            let mut unhandled = unhandled.borrow_mut();
            unhandled.retain(|(known, _)| *known != id);
            if let Some(error) = error
                && unhandled.len() < MAX_REJECTIONS
            {
                unhandled.push((id, error));
            }
        },
    )));
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(e) => return failed(ChildOutcome::ScriptError, e.to_string(), started),
    };

    let evaluated = context.with(|ctx| {
        let run_timer = install_globals(&ctx, &shared, limits).map_err(|e| caught(&ctx, e))?;
        // Made before the code runs and without its globals, so the code can't settle it.
        let (idle, _resolve, _reject) = Promise::new(&ctx).map_err(|e| caught(&ctx, e))?;
        let (module, promise) = Module::declare(ctx.clone(), MAIN_MODULE, code)
            .and_then(Module::eval)
            .map_err(|e| caught(&ctx, e))?;
        let mut finished = false;
        loop {
            // Work the module started but didn't await still has to run: `main()` without `await`.
            // Finishing `idle`, which never settles, runs whatever is queued.
            let current = if finished { &idle } else { &promise };
            match current.finish::<Value>() {
                Ok(_) => finished = true,
                Err(Error::WouldBlock) => {
                    if timers_fired.get() >= limits.max_timers {
                        shared.borrow_mut().limit_hit.get_or_insert(format!(
                            "more than {} timer callbacks",
                            limits.max_timers
                        ));
                        return Err(ScriptError {
                            message: format!("stopped after {} timer callbacks", limits.max_timers),
                            stack: None,
                        });
                    }
                    match run_timer.call::<_, bool>((finished,)) {
                        Ok(true) => timers_fired.set(timers_fired.get() + 1),
                        Ok(false) if finished => break,
                        Ok(false) => {
                            return Err(ScriptError {
                                message: "the code awaited a promise that never settles".into(),
                                stack: None,
                            });
                        }
                        Err(e) => return Err(caught(&ctx, e)),
                    }
                }
                Err(e) => return Err(caught(&ctx, e)),
            }
        }
        if let Some((_, error)) = rejections.borrow_mut().drain(..).next() {
            return Err(error);
        }
        let result = export_default(&ctx, &module, limits.max_result_bytes);
        if interrupted.get() {
            return Err(ScriptError::default());
        }
        result.or_else(|error| {
            if error.message.contains("out of memory") {
                return Err(error);
            }
            // The run did its work; a result JSON can't hold must not cost the user the files.
            push_log(
                &mut shared.borrow_mut(),
                LogLevel::Warn,
                format!("the default export can't be returned: {}", error.message),
                limits.max_log_bytes,
            );
            Ok(None)
        })
    });

    let memory_used_bytes = u64::try_from(runtime.memory_usage().memory_used_size).unwrap_or(0);
    let mut shared = shared.take();
    let (outcome, error, result) = match evaluated {
        Ok(result) if shared.limit_hit.is_none() => (ChildOutcome::Ok, None, result),
        Ok(result) => (
            ChildOutcome::LimitExceeded,
            shared.limit_hit.clone().map(|message| ScriptError {
                message,
                stack: None,
            }),
            result,
        ),
        Err(mut error) => {
            let outcome = if interrupted.get() {
                error.message = format!("the code ran for more than {} seconds", budget.as_secs());
                ChildOutcome::TimedOut
            } else if error.message.contains("out of memory") {
                ChildOutcome::OutOfMemory
            } else if shared.limit_hit.is_some() {
                ChildOutcome::LimitExceeded
            } else if shared.refused.is_some() {
                ChildOutcome::PackageRefused
            } else {
                ChildOutcome::ScriptError
            };
            (outcome, Some(error), None)
        }
    };
    let short = |text: String| truncate(&text, MAX_ERROR_BYTES).to_owned();
    RunReport {
        outcome,
        error: error.map(|error| ScriptError {
            message: short(error.message),
            stack: error.stack.map(short),
        }),
        result,
        logs: std::mem::take(&mut shared.logs),
        logs_truncated: shared.logs_truncated,
        files: std::mem::take(&mut shared.files),
        stats: RunStats {
            run_ms: elapsed_ms(started),
            memory_used_bytes,
            timers_fired: timers_fired.get(),
        },
    }
}

fn install_globals<'js>(
    ctx: &Ctx<'js>,
    shared: &Rc<RefCell<Shared>>,
    limits: RunLimits,
) -> rquickjs::Result<Function<'js>> {
    let host = Object::new(ctx.clone())?;

    let logs = shared.clone();
    host.set(
        "log",
        Function::new(ctx.clone(), move |level: String, text: String| {
            push_log(
                &mut logs.borrow_mut(),
                log_level(&level),
                text,
                limits.max_log_bytes,
            );
        })?,
    )?;
    host.set(
        "utf8Encode",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, text: String| {
            TypedArray::<u8>::new(ctx, text.into_bytes())
        })?,
    )?;
    host.set(
        "utf8Decode",
        Function::new(ctx.clone(), |bytes: TypedArray<'js, u8>| {
            String::from_utf8_lossy(&copy_bytes(&bytes)).into_owned()
        })?,
    )?;
    host.set(
        "random",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, len: usize| {
            let mut buf = vec![0u8; len.min(65536)];
            // SAFETY: getentropy writes exactly `chunk.len()` bytes, at most 256, into `chunk`.
            for chunk in buf.chunks_mut(256) {
                let got = unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) };
                if got != 0 {
                    return Err(Exception::throw_message(&ctx, "no randomness source"));
                }
            }
            TypedArray::<u8>::new(ctx, buf)
        })?,
    )?;
    let files = shared.clone();
    host.set(
        "writeFile",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, name: String, mime: String, bytes: TypedArray<'js, u8>| {
                write_file(
                    &mut files.borrow_mut(),
                    &name,
                    &mime,
                    &copy_bytes(&bytes),
                    limits,
                )
                .map_err(|message| Exception::throw_message(&ctx, &message))
            },
        )?,
    )?;

    let prelude: Function = ctx.eval(PRELUDE)?;
    prelude.call((host,))
}

/// Copies a Uint8Array's bytes out of the engine; a detached buffer reads as empty.
fn copy_bytes(array: &TypedArray<'_, u8>) -> Vec<u8> {
    // SAFETY: the pointer is read and copied before any JavaScript runs again.
    array
        .as_raw()
        .map(|raw| unsafe { raw.as_ref() }.to_vec())
        .unwrap_or_default()
}

fn push_log(shared: &mut Shared, level: LogLevel, text: String, max_bytes: usize) {
    if shared.logs_truncated {
        return;
    }
    let room = max_bytes.checked_sub(shared.log_bytes + LOG_LINE_BYTES);
    if room.is_none_or(|room| text.len() > room) {
        let mut cut = room.unwrap_or_default();
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut > 0 {
            shared.logs.push(LogLine {
                level,
                text: text[..cut].to_owned(),
            });
        }
        shared.log_bytes = max_bytes;
        shared.logs_truncated = true;
        return;
    }
    shared.log_bytes += text.len() + LOG_LINE_BYTES;
    shared.logs.push(LogLine { level, text });
}

fn log_level(level: &str) -> LogLevel {
    match level {
        "info" => LogLevel::Info,
        "warn" => LogLevel::Warn,
        "error" => LogLevel::Error,
        "debug" => LogLevel::Debug,
        _ => LogLevel::Log,
    }
}

fn write_file(
    shared: &mut Shared,
    name: &str,
    mime: &str,
    bytes: &[u8],
    limits: RunLimits,
) -> Result<(), String> {
    let name = sanitize_file_name(name).ok_or("grengin.writeFile: the file name is empty")?;
    let replaced = shared.files.iter().position(|f| f.name == name);
    let count = shared.files.len() + usize::from(replaced.is_none());
    if count > limits.max_files {
        let message = format!(
            "grengin.writeFile: at most {} files per run",
            limits.max_files
        );
        shared.limit_hit.get_or_insert(message.clone());
        return Err(message);
    }
    let previous = replaced.map_or(0, |i| decoded_len(&shared.files[i].data_base64));
    let total = shared.file_bytes - previous + bytes.len();
    if total > limits.max_file_bytes {
        let message = format!(
            "grengin.writeFile: files may total at most {} MiB per run",
            limits.max_file_bytes / (1024 * 1024)
        );
        shared.limit_hit.get_or_insert(message.clone());
        return Err(message);
    }
    let file = OutputFile {
        mime: if is_mime(mime.trim()) {
            mime.trim().to_ascii_lowercase()
        } else {
            mime_for(&name).to_owned()
        },
        name,
        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
    };
    shared.file_bytes = total;
    match replaced {
        Some(i) => shared.files[i] = file,
        None => shared.files.push(file),
    }
    Ok(())
}

pub fn is_mime(value: &str) -> bool {
    value.len() <= 127
        && value.contains('/')
        && value.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
}

fn decoded_len(b64: &str) -> usize {
    b64.len() / 4 * 3 - b64.chars().rev().take_while(|&c| c == '=').count()
}

/// Keeps a plain file name: no directories, no control characters, at most 120 bytes.
pub fn sanitize_file_name(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if "<>:\"|?*".contains(c) { '_' } else { c })
        .collect();
    let cleaned = cleaned
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end();
    if cleaned.is_empty() {
        return None;
    }
    let mut cut = cleaned.len().min(MAX_FILE_NAME);
    while !cleaned.is_char_boundary(cut) {
        cut -= 1;
    }
    // The parent runs this again on the result, so a cut must not leave a trailing space.
    Some(cleaned[..cut].trim_end().to_owned())
}

pub fn mime_for(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "pdf" => "application/pdf",
        "csv" => "text/csv",
        "json" => "application/json",
        "md" => "text/markdown",
        "html" | "htm" => "text/html",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "zip" => "application/zip",
        "txt" | "log" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn export_default<'js>(
    ctx: &Ctx<'js>,
    module: &Module<'js, rquickjs::module::Evaluated>,
    max_bytes: usize,
) -> Result<Option<serde_json::Value>, ScriptError> {
    let Ok(value) = module.get::<_, Value>("default") else {
        ctx.catch();
        return Ok(None);
    };
    if value.is_undefined() {
        return Ok(None);
    }
    let Some(json) = ctx.json_stringify(value).map_err(|e| caught(ctx, e))? else {
        return Ok(None);
    };
    let json = json.to_string().map_err(|e| caught(ctx, e))?;
    let fits = json.len() <= max_bytes && nesting(&json) <= MAX_RESULT_DEPTH;
    // A lone surrogate is valid in JavaScript's JSON but not in serde_json's.
    let parsed = fits.then(|| serde_json::from_str(&json).ok()).flatten();
    Ok(Some(parsed.unwrap_or_else(|| {
        serde_json::json!({
            "truncated": true,
            "bytes": json.len(),
            "text": truncate(&json, max_bytes),
        })
    })))
}

/// Deepest array or object level of a JSON text.
fn nesting(json: &str) -> usize {
    let (mut depth, mut deepest, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in json.bytes() {
        match (in_string, byte) {
            (true, _) if escaped => escaped = false,
            (true, b'\\') => escaped = true,
            (_, b'"') => in_string = !in_string,
            (false, b'[' | b'{') => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            (false, b']' | b'}') => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

fn truncate(text: &str, max: usize) -> &str {
    let mut cut = text.len().min(max);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

fn caught(ctx: &Ctx<'_>, error: Error) -> ScriptError {
    if !matches!(error, Error::Exception) {
        return ScriptError {
            message: error.to_string(),
            stack: None,
        };
    }
    thrown(ctx, ctx.catch())
}

fn identity(value: &Value<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn thrown<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> ScriptError {
    if let Some(exception) = value.as_exception() {
        return ScriptError {
            message: exception.message().unwrap_or_else(|| "error".into()),
            stack: exception.stack().filter(|s| !s.trim().is_empty()),
        };
    }
    let message = ctx
        .json_stringify(value)
        .inspect_err(|_| drop(ctx.catch()))
        .ok()
        .flatten()
        .and_then(|s| s.to_string().ok())
        .unwrap_or_else(|| "a non-Error value was thrown".into());
    ScriptError {
        message: format!("thrown: {message}"),
        stack: None,
    }
}

fn failed(outcome: ChildOutcome, message: String, started: Instant) -> RunReport {
    RunReport {
        outcome,
        error: Some(ScriptError {
            message,
            stack: None,
        }),
        result: None,
        logs: Vec::new(),
        logs_truncated: false,
        files: Vec::new(),
        stats: RunStats {
            run_ms: elapsed_ms(started),
            ..RunStats::default()
        },
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_flattened_and_cleaned() {
        assert_eq!(
            sanitize_file_name("../../etc/passwd").as_deref(),
            Some("passwd")
        );
        assert_eq!(
            sanitize_file_name("report?.docx").as_deref(),
            Some("report_.docx")
        );
        assert_eq!(sanitize_file_name("..hidden").as_deref(), Some("hidden"));
        assert_eq!(sanitize_file_name(" / "), None);
        assert_eq!(sanitize_file_name(". .."), None);
        assert_eq!(
            sanitize_file_name(&"a".repeat(300)).map(|s| s.len()),
            Some(120)
        );
        let cut_at_a_space = sanitize_file_name(&format!("{} b", "a".repeat(119))).unwrap();
        assert_eq!(cut_at_a_space, "a".repeat(119));
        assert_eq!(
            sanitize_file_name(&cut_at_a_space).as_deref(),
            Some(cut_at_a_space.as_str())
        );
    }

    #[test]
    fn file_caps_are_enforced_and_rewrites_replace() {
        let limits = RunLimits {
            max_files: 2,
            max_file_bytes: 10,
            ..RunLimits::default()
        };
        let mut shared = Shared::default();
        write_file(&mut shared, "a.txt", "", b"12345", limits).unwrap();
        write_file(&mut shared, "a.txt", "", b"123456", limits).unwrap();
        assert_eq!(shared.files.len(), 1);
        assert_eq!(shared.file_bytes, 6);
        assert_eq!(shared.files[0].mime, "text/plain");
        write_file(&mut shared, "b.bin", "", b"1234", limits).unwrap();
        assert!(write_file(&mut shared, "c.bin", "", b"1", limits).is_err());
        assert!(write_file(&mut shared, "b.bin", "", b"12345", limits).is_err());
        assert!(shared.limit_hit.is_some());
    }

    #[test]
    fn an_unusable_type_falls_back_to_the_file_name() {
        let mut shared = Shared::default();
        for (mime, stored) in [
            ("Text/CSV; charset=utf-8", "text/csv; charset=utf-8"),
            ("csv", "application/pdf"),
            ("text/\u{0}csv", "application/pdf"),
        ] {
            write_file(&mut shared, "a.pdf", mime, b"1", RunLimits::default()).unwrap();
            assert_eq!(shared.files[0].mime, stored);
        }
    }

    #[test]
    fn nesting_ignores_brackets_inside_strings() {
        assert_eq!(nesting("1"), 0);
        assert_eq!(nesting(r#"{"a":[{"b":1}],"c":[]}"#), 3);
        assert_eq!(nesting(r#"["[[[", "\"[[", "\\", []]"#), 2);
    }

    #[test]
    fn logs_stop_at_the_cap_on_a_char_boundary() {
        let mut shared = Shared::default();
        push_log(
            &mut shared,
            LogLevel::Log,
            "héllo".into(),
            LOG_LINE_BYTES + 4,
        );
        push_log(
            &mut shared,
            LogLevel::Log,
            "more".into(),
            LOG_LINE_BYTES + 4,
        );
        assert!(shared.logs_truncated);
        assert_eq!(shared.logs.len(), 1);
        assert_eq!(shared.logs[0].text, "hél");
    }
}
