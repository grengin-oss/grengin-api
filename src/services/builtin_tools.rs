// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashMap, sync::OnceLock};

use base64::Engine;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    dto::{
        chat_stream::{
            ChatStreamToolCall, ChatStreamToolInput, ChatToolKind, CodeLogLine, CodePackage,
            CodeRunDetails, CodeRunError, CodeRunLimits, CodeRunOutcome, CodeRunStats,
            ConnectorResultSummary, GeneratedFile, ToolCallState,
        },
        skills::SkillToolsConfig,
    },
    models::{files, mcp_access_policies::McpPermission, skills},
    services::{
        chat_helpers::effective_native_web_search,
        file_storage::{FileWrite, StorageCategory, replace_file_bytes, store_file_bytes},
        llm_usage_gate::estimate_text_tokens,
        mcp_tools::McpToolDescriptor,
        npm_cdn,
        sandbox_runner::{self, RunOutcome, SandboxRun},
    },
    state::AppState,
};

pub const FLINT_CHART_SKILL: &str = "flint-chart-author";
pub const CODE_INTERPRETER_SKILL: &str = "code-interpreter";
pub const FLINT_CHART_VERSION: &str = "1.2.1";
const EXPERIMENT_FLAG: &str = "EXPERIMENTAL_JS_SANDBOX";
// The Flint guide adds about 10,000 tokens to every request, so charts can be left out.
const CHARTS_FLAG: &str = "EXPERIMENTAL_FLINT_CHARTS";
const MODEL_LOG_CHARS: usize = 8 * 1024;
const MAX_RUNS_PER_REPLY: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinTool {
    RunJs,
    ValidateFlintChart,
}

impl BuiltinTool {
    const ALL: [Self; 2] = [Self::RunJs, Self::ValidateFlintChart];

    pub fn name(self) -> &'static str {
        match self {
            Self::RunJs => "run_js",
            Self::ValidateFlintChart => "validate_flint_chart",
        }
    }

    fn skill(self) -> &'static str {
        match self {
            Self::RunJs => CODE_INTERPRETER_SKILL,
            Self::ValidateFlintChart => FLINT_CHART_SKILL,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::RunJs => "Run code",
            Self::ValidateFlintChart => "Check chart",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::RunJs => {
                "Run JavaScript (an ES module, top-level await allowed) in an isolated QuickJS \
                 sandbox with no network or file system. Import npm packages as \
                 npm:<name>@<exact version>, e.g. `import { Document, Packer } from \
                 \"npm:docx@9.16.2\"`. Save output files with grengin.writeFile(name, data, \
                 mime?) where data is a string, Uint8Array, ArrayBuffer or Blob; the user gets \
                 a download button for each. console.log output and the default export come \
                 back to you. Limits: 30 s CPU, 256 MiB memory, 10 files, 20 MiB of files."
            }
            Self::ValidateFlintChart => {
                "Validate a flint-chart ChartAssemblyInput with the real Flint compiler \
                 (Vega-Lite backend). Returns {valid, errors, warnings}. Call it before emitting \
                 a Flint chart artifact."
            }
        }
    }

    fn input_schema(self) -> Value {
        match self {
            Self::RunJs => json!({
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "The JavaScript module to run." },
                    "purpose": { "type": "string", "description": "One short sentence the user sees, e.g. \"Build the quarterly report as a Word file\"." }
                },
                "required": ["code", "purpose"],
                "additionalProperties": false
            }),
            Self::ValidateFlintChart => json!({
                "type": "object",
                "properties": {
                    "chart": { "type": "object", "description": "The complete ChartAssemblyInput: data, semantic_types and chart_spec." }
                },
                "required": ["chart"],
                "additionalProperties": false
            }),
        }
    }

    fn descriptor(self) -> McpToolDescriptor {
        McpToolDescriptor {
            openai_name: self.name().into(),
            server_id: Uuid::nil(),
            server_name: "Grengin".into(),
            server_description: None,
            server_icon: None,
            tool_id: Uuid::nil(),
            original_name: self.name().into(),
            title: Some(self.title().into()),
            description: Some(self.description().into()),
            input_schema: self.input_schema(),
            is_read_only: true,
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
            permission: McpPermission::Full,
            builtin: Some(self),
        }
    }
}

pub fn experiment_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(EXPERIMENT_FLAG).is_ok_and(|v| v == "1"))
}

fn charts_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var(CHARTS_FLAG).map_or(true, |v| v != "0"))
}

// Kept out of the database so a server can go back to a build without the experiment: a seeded
// migration would stop older builds from starting, and leftover built-in rows would reach every chat.
// The Flint text is Microsoft's flint-chart-author SKILL.md, vendored unchanged from
// microsoft/flint-chart@d0c246c (MIT, see vendor/flint-chart-author/LICENSE), after our host rules.
const EXPERIMENTAL_SKILLS: [(Uuid, &str, &str, &str, &str, &str); 2] = [
    (
        Uuid::from_u128(2),
        FLINT_CHART_SKILL,
        "Flint Charts",
        "Draws Flint charts in the message, after a preview check with the Flint compiler.",
        "📊",
        concat!(
            include_str!("../experimental_skills/flint_chart_host_rules.md"),
            "\n",
            include_str!("../experimental_skills/vendor/flint-chart-author/SKILL.md")
        ),
    ),
    (
        Uuid::from_u128(3),
        CODE_INTERPRETER_SKILL,
        "Code Interpreter",
        "Runs JavaScript in a sandbox to build files such as Word, PDF, Excel and PowerPoint documents.",
        "🧮",
        include_str!("../experimental_skills/code_interpreter.md"),
    ),
];

pub fn experimental_skill(id: Uuid) -> Option<skills::Model> {
    experimental_skills()
        .into_iter()
        .find(|skill| skill.id == id)
}

pub fn experimental_skills() -> Vec<skills::Model> {
    if !experiment_enabled() {
        return Vec::new();
    }
    let now = chrono::Utc::now();
    EXPERIMENTAL_SKILLS
        .iter()
        .filter(|(_, identifier, ..)| *identifier != FLINT_CHART_SKILL || charts_enabled())
        .map(
            |&(id, identifier, name, description, avatar, instructions)| skills::Model {
                id,
                identifier: identifier.to_string(),
                name: name.to_string(),
                description: Some(description.to_string()),
                avatar: Some(avatar.to_string()),
                instructions: Some(instructions.to_string()),
                tools_config: None,
                is_builtin: true,
                is_active: true,
                department_id: None,
                user_id: None,
                created_at: now,
                updated_at: now,
            },
        )
        .collect()
}

fn is_experimental(skill: &skills::Model) -> bool {
    EXPERIMENTAL_SKILLS.iter().any(|(id, ..)| *id == skill.id)
}

// Gemini refuses a request with both its web search and function tools, unless it carries a flag
// the provider plugin doesn't send. The user asked for the search, so the built-in tools give way.
const NO_TOOLS_WITH_WEB_SEARCH: &str = "gemini";

pub fn drop_skills_that_break_web_search(
    active_skills: &mut Vec<skills::Model>,
    provider_id: &str,
    web_search: bool,
    model_supports_web_search: bool,
) {
    let requested = web_search
        || active_skills
            .iter()
            .filter_map(|skill| skill.tools_config.as_ref())
            .any(|config| SkillToolsConfig::from_json(config).web_search);
    if provider_id == NO_TOOLS_WITH_WEB_SEARCH
        && effective_native_web_search(requested, model_supports_web_search)
    {
        active_skills.retain(|skill| !is_experimental(skill));
    }
}

/// Prompt tokens the built-in skills take. They come on top of the context budget: that budget is
/// smaller than the chart guide, so counting them would leave no room for project files.
pub fn builtin_prompt_tokens(active_skills: &[skills::Model]) -> usize {
    active_skills
        .iter()
        .filter(|skill| is_experimental(skill))
        .filter_map(|skill| skill.instructions.as_deref())
        .map(|text| usize::try_from(estimate_text_tokens(text)).unwrap_or_default())
        .sum()
}

/// Adds the built-in tools whose skills are active. Call after connector tools are named, so
/// request-local renaming never touches these names.
pub fn add_builtin_tools<'a>(
    lookup: &mut HashMap<String, McpToolDescriptor>,
    active_skills: impl IntoIterator<Item = &'a str>,
) {
    if !experiment_enabled() {
        return;
    }
    let active: Vec<&str> = active_skills.into_iter().collect();
    for tool in BuiltinTool::ALL {
        if active.contains(&tool.skill()) {
            lookup.insert(tool.name().into(), tool.descriptor());
        }
    }
}

/// A built-in call shows its code: it is ours to run, not a connector's data to hide.
pub fn mark_code_call(
    call: &mut ChatStreamToolCall,
    descriptor: Option<&McpToolDescriptor>,
    arguments: Option<&Value>,
) {
    if descriptor.is_some_and(|tool| tool.builtin.is_some()) {
        call.kind = Some(ChatToolKind::Code);
        call.input = arguments.map(|value| ChatStreamToolInput::Json {
            value: value.clone(),
        });
    }
}

pub fn code_run_summary(details: &CodeRunDetails) -> ConnectorResultSummary {
    let text = match (details.outcome, details.files.len()) {
        (CodeRunOutcome::Ok, 0) => "Done".to_string(),
        (CodeRunOutcome::Ok, 1) => format!("Created {}", details.files[0].name),
        (CodeRunOutcome::Ok, n) => format!("Created {n} files"),
        (CodeRunOutcome::ScriptError, _) => "The code failed".into(),
        (CodeRunOutcome::TimedOut, _) => "Timed out".into(),
        (CodeRunOutcome::OutOfMemory, _) => "Ran out of memory".into(),
        (CodeRunOutcome::LimitExceeded, _) => "Hit a sandbox limit".into(),
        (CodeRunOutcome::PackageRefused, _) => "A package was refused".into(),
        (CodeRunOutcome::Crashed, _) => "The sandbox crashed".into(),
        (CodeRunOutcome::Unavailable, _) => "The sandbox is unavailable".into(),
        (CodeRunOutcome::InvalidInput, _) => "Invalid input".into(),
    };
    ConnectorResultSummary {
        text,
        item_count: (!details.files.is_empty()).then_some(details.files.len()),
        items: details.files.iter().map(|f| f.name.clone()).collect(),
    }
}

pub struct BuiltinRun {
    pub details: CodeRunDetails,
    pub state: ToolCallState,
    pub timeout_s: Option<u64>,
    pub is_error: bool,
    pub model_output: Value,
}

/// What the built-in tools did so far in one reply. Models often rebuild a file to improve it;
/// each rebuild updates the same stored file instead of adding a near-duplicate.
#[derive(Default)]
pub struct ReplyRuns {
    runs: usize,
    files: HashMap<String, files::Model>,
}

pub async fn execute(
    app_state: &AppState,
    user_id: Uuid,
    tool: BuiltinTool,
    args: &Value,
    reply: &mut ReplyRuns,
) -> BuiltinRun {
    // A model can ask for any number of runs in one round, so the round limit doesn't bound them.
    reply.runs += 1;
    if reply.runs > MAX_RUNS_PER_REPLY {
        return refused(
            CodeRunOutcome::LimitExceeded,
            &format!("a reply can run code at most {MAX_RUNS_PER_REPLY} times"),
        );
    }
    let purpose = args
        .get("purpose")
        .and_then(Value::as_str)
        .map(|purpose| purpose.replace('\0', ""));
    let code = match tool {
        BuiltinTool::RunJs => args.get("code").and_then(Value::as_str).map(str::to_owned),
        BuiltinTool::ValidateFlintChart => args
            .get("chart")
            .filter(|c| c.is_object())
            .map(chart_check_script),
    };
    let Some(code) = code.filter(|c| !c.trim().is_empty()) else {
        let message = match tool {
            BuiltinTool::RunJs => "`code` must be a non-empty string",
            BuiltinTool::ValidateFlintChart => "`chart` must be a ChartAssemblyInput object",
        };
        return refused(CodeRunOutcome::InvalidInput, message);
    };
    let purpose = purpose.or_else(|| {
        (tool == BuiltinTool::ValidateFlintChart).then(|| chart_purpose(&args["chart"]))
    });
    let run = sandbox_runner::run(
        &code,
        &npm_cdn::cache_dir(&app_state.settings.file_storage_root),
    )
    .await;
    // A failed run can still have written partial files; storing them would replace a good version
    // from an earlier step in the same reply.
    let (files, store_error) = if run.outcome == RunOutcome::Ok {
        store_files(
            app_state,
            user_id,
            &run,
            purpose.as_deref(),
            &mut reply.files,
        )
        .await
    } else {
        (Vec::new(), None)
    };
    // A run_js script is already in the call's input; only the chart check's generated script isn't.
    let shown_code = (tool == BuiltinTool::ValidateFlintChart).then(|| code.clone());
    let details = details(shown_code, purpose, &run, files, store_error);
    let model_output = model_output(tool, &details, &code);
    let state = match details.outcome {
        CodeRunOutcome::Ok => ToolCallState::Done,
        CodeRunOutcome::TimedOut => ToolCallState::TimedOut,
        CodeRunOutcome::Unavailable => ToolCallState::Unreachable,
        _ => ToolCallState::AppError,
    };
    BuiltinRun {
        is_error: details.outcome != CodeRunOutcome::Ok,
        details,
        state,
        timeout_s: run.timeout_s,
        model_output,
    }
}

/// A fixed module around the model's chart; the chart is a JSON literal, so it can't add code.
/// When the chart is invalid, the result also lists what the chart type accepts, so the model can
/// repair it in one step instead of guessing channel by channel.
fn chart_check_script(chart: &Value) -> String {
    format!(
        "import {{ validateChart, vlAllTemplateDefs, vlGetTemplateChannels }} from \"npm:flint-chart@{FLINT_CHART_VERSION}\";\n\
         const chart = {chart};\n\
         const report = validateChart(chart, \"vegalite\");\n\
         const text = (w) => (typeof w === \"string\" ? w : w.message ?? JSON.stringify(w));\n\
         const type = chart.chart_spec?.chartType;\n\
         const known = vlAllTemplateDefs.some((d) => d.chart === type);\n\
         export default {{\n\
         \x20 valid: report.valid,\n\
         \x20 errors: report.errors.map(text),\n\
         \x20 warnings: report.warnings.filter((w) => w.severity === \"warning\").map(text),\n\
         \x20 ...(report.valid ? {{}} : known\n\
         \x20   ? {{ channels: vlGetTemplateChannels(type) }}\n\
         \x20   : {{ chart_types: vlAllTemplateDefs.map((d) => d.chart) }}),\n\
         }};\n"
    )
}

fn chart_purpose(chart: &Value) -> String {
    let spec = &chart["chart_spec"];
    match (spec["title"].as_str(), spec["chartType"].as_str()) {
        (Some(title), _) if !title.trim().is_empty() => {
            format!("Check \u{201c}{}\u{201d}", title.trim())
        }
        (_, Some(kind)) => format!("Check the {}", kind.to_lowercase()),
        _ => "Check the chart".to_owned(),
    }
}

fn refused(outcome: CodeRunOutcome, message: &str) -> BuiltinRun {
    let details = CodeRunDetails {
        code: None,
        purpose: None,
        outcome,
        packages: Vec::new(),
        logs: Vec::new(),
        logs_truncated: false,
        result: None,
        error: Some(CodeRunError {
            message: message.into(),
            stack: None,
        }),
        files: Vec::new(),
        stats: CodeRunStats::default(),
        limits: limits(),
    };
    BuiltinRun {
        model_output: json!({ "outcome": outcome, "error": message }),
        details,
        state: ToolCallState::AppError,
        timeout_s: None,
        is_error: true,
    }
}

async fn store_files(
    app_state: &AppState,
    user_id: Uuid,
    run: &SandboxRun,
    purpose: Option<&str>,
    reply_files: &mut HashMap<String, files::Model>,
) -> (Vec<GeneratedFile>, Option<String>) {
    let root = &app_state.settings.file_storage_root;
    let mut stored = Vec::new();
    for file in run.report.iter().flat_map(|r| &r.files) {
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&file.data_base64) else {
            return (stored, Some(format!("{} could not be decoded", file.name)));
        };
        // Generated files follow the server's size limit for uploads.
        let max_bytes = app_state.settings.attachments.max_file_bytes;
        if bytes.len() as u64 > max_bytes {
            return (
                stored,
                Some(format!(
                    "{} is larger than this server's {max_bytes}-byte file limit",
                    file.name
                )),
            );
        }
        let saved = match reply_files.get(&file.name).cloned() {
            Some(previous) => replace_file_bytes(
                &app_state.database,
                root,
                previous,
                &bytes,
                &file.mime,
                purpose.map(str::to_owned),
            )
            .await
            .map(|model| (model, true)),
            None => {
                let write = FileWrite {
                    id: Uuid::new_v4(),
                    category: StorageCategory::File,
                    name: &file.name,
                    content_type: &file.mime,
                    bytes: &bytes,
                    content_sha256: None,
                    description: purpose.map(str::to_owned),
                    metadata: Some(json!({ "source": "run_js" })),
                };
                store_file_bytes(&app_state.database, root, user_id, write)
                    .await
                    .map(|model| (model, false))
            }
        };
        match saved {
            Ok((model, updated)) => {
                stored.push(GeneratedFile {
                    file_id: model.id,
                    name: file.name.clone(),
                    content_type: file.mime.clone(),
                    size: bytes.len(),
                    updated,
                });
                reply_files.insert(file.name.clone(), model);
            }
            Err(e) => {
                eprintln!("generated file could not be saved: {e:?}");
                return (stored, Some(format!("{} could not be saved", file.name)));
            }
        }
    }
    (stored, None)
}

fn limits() -> CodeRunLimits {
    let limits = js_sandbox::protocol::RunLimits::default();
    CodeRunLimits {
        wall_ms: u64::try_from(sandbox_runner::WALL_LIMIT.as_millis()).unwrap_or(u64::MAX),
        cpu_ms: limits.cpu_ms,
        memory_bytes: limits.memory_bytes,
        max_files: limits.max_files,
        max_file_bytes: limits.max_file_bytes,
    }
}

fn details(
    code: Option<String>,
    purpose: Option<String>,
    run: &SandboxRun,
    files: Vec<GeneratedFile>,
    store_error: Option<String>,
) -> CodeRunDetails {
    let report = run.report.as_ref();
    let mut outcome = match run.outcome {
        RunOutcome::Ok => CodeRunOutcome::Ok,
        RunOutcome::ScriptError => CodeRunOutcome::ScriptError,
        RunOutcome::TimedOut => CodeRunOutcome::TimedOut,
        RunOutcome::OutOfMemory => CodeRunOutcome::OutOfMemory,
        RunOutcome::LimitExceeded => CodeRunOutcome::LimitExceeded,
        RunOutcome::PackageRefused => CodeRunOutcome::PackageRefused,
        RunOutcome::Crashed => CodeRunOutcome::Crashed,
        RunOutcome::Unavailable => CodeRunOutcome::Unavailable,
    };
    let mut error = report
        .and_then(|r| r.error.as_ref())
        .map(|e| CodeRunError {
            message: e.message.clone(),
            stack: e.stack.clone(),
        })
        .or_else(|| {
            run.failure.clone().map(|message| CodeRunError {
                message,
                stack: None,
            })
        });
    if let Some(message) = store_error {
        outcome = CodeRunOutcome::Unavailable;
        error = Some(CodeRunError {
            message,
            stack: None,
        });
    }
    CodeRunDetails {
        code,
        purpose,
        outcome,
        packages: run
            .modules
            .iter()
            .map(|m| CodePackage {
                url: m.url.clone(),
                sha256: m.sha256.clone(),
                bytes: m.bytes,
                cached: m.cached,
            })
            .collect(),
        logs: report
            .map(|r| {
                r.logs
                    .iter()
                    .map(|l| CodeLogLine {
                        level: serde_json::to_value(l.level)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_owned))
                            .unwrap_or_else(|| "log".into()),
                        text: l.text.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        logs_truncated: report.is_some_and(|r| r.logs_truncated),
        result: report.and_then(|r| r.result.clone()),
        error,
        files,
        stats: CodeRunStats {
            wall_ms: run.wall_ms,
            run_ms: report.map_or(0, |r| r.stats.run_ms),
            memory_used_bytes: report.map_or(0, |r| r.stats.memory_used_bytes),
            modules: run.modules.len(),
            module_bytes: run.modules.iter().map(|m| m.bytes).sum(),
            timers_fired: report.map_or(0, |r| r.stats.timers_fired),
        },
        limits: limits(),
    }
}

/// What the model gets back: enough to repair or describe the run, never file bytes.
/// QuickJS messages don't name the callee ("not a function"), so quote the model's own line the
/// stack points at.
fn failing_line(code: &str, stack: &str) -> Option<String> {
    let marker = format!("{}:", js_sandbox::resolve::MAIN_MODULE);
    let at = stack.find(&marker)? + marker.len();
    let number: usize = stack[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    let text = code.lines().nth(number.checked_sub(1)?)?.trim();
    let text: String = text.chars().take(200).collect();
    Some(format!("{number}: {text}"))
}

fn model_output(tool: BuiltinTool, details: &CodeRunDetails, code: &str) -> Value {
    if tool == BuiltinTool::ValidateFlintChart && details.outcome == CodeRunOutcome::Ok {
        return details
            .result
            .clone()
            .unwrap_or_else(|| json!({ "valid": false }));
    }
    let mut logs = String::new();
    for line in &details.logs {
        if logs.len() + line.text.len() > MODEL_LOG_CHARS {
            logs.push_str("\n[logs truncated]");
            break;
        }
        if !logs.is_empty() {
            logs.push('\n');
        }
        if line.level != "log" {
            logs.push_str(&format!("[{}] ", line.level));
        }
        logs.push_str(&line.text);
    }
    let mut output = json!({
        "outcome": details.outcome,
        "files": details.files.iter().map(|f| json!({ "name": f.name, "content_type": f.content_type, "size": f.size, "replaced_earlier_version": f.updated })).collect::<Vec<_>>(),
    });
    if !logs.is_empty() {
        output["logs"] = Value::from(logs);
    }
    if let Some(result) = &details.result {
        output["result"] = result.clone();
    }
    if let Some(error) = &details.error {
        output["error"] = json!({ "message": error.message, "stack": error.stack });
        if let Some(line) = error
            .stack
            .as_deref()
            .and_then(|stack| failing_line(code, stack))
        {
            output["error"]["line"] = Value::from(line);
        }
    }
    if !details.files.is_empty() {
        output["note"] = Value::from(
            "The user already sees a download button for each file under this step. Refer to files by name; do not invent links.",
        );
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_tools_join_only_for_their_active_skill() {
        let mut lookup = HashMap::new();
        add_builtin_tools(&mut lookup, ["artifact-create"]);
        assert!(lookup.is_empty());
        if experiment_enabled() {
            add_builtin_tools(&mut lookup, [FLINT_CHART_SKILL]);
            assert_eq!(
                lookup.keys().collect::<Vec<_>>(),
                vec!["validate_flint_chart"]
            );
            assert_eq!(
                lookup["validate_flint_chart"].builtin,
                Some(BuiltinTool::ValidateFlintChart)
            );
        }
    }

    fn skill(id: u128, text: &str) -> skills::Model {
        skills::Model {
            id: Uuid::from_u128(id),
            identifier: "x".into(),
            name: "x".into(),
            description: None,
            avatar: None,
            instructions: Some(text.into()),
            tools_config: None,
            is_builtin: true,
            is_active: true,
            department_id: None,
            user_id: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn gemini_web_search_goes_without_the_built_in_tools() {
        let kept = |provider: &str, web_search: bool, supported: bool| {
            let mut active = vec![skill(1, "a"), skill(3, "b")];
            drop_skills_that_break_web_search(&mut active, provider, web_search, supported);
            active.len()
        };
        assert_eq!(kept("gemini", true, true), 1);
        assert_eq!(kept("gemini", false, true), 2);
        assert_eq!(kept("gemini", true, false), 2);
        assert_eq!(kept("openai", true, true), 2);
    }

    #[test]
    fn only_the_built_in_skills_count_as_extra_prompt() {
        assert_eq!(builtin_prompt_tokens(&[skill(1, "12345678")]), 0);
        assert_eq!(
            builtin_prompt_tokens(&[skill(1, "12345678"), skill(3, "12345678")]),
            2
        );
    }

    #[test]
    fn the_chart_check_embeds_the_chart_as_data() {
        let chart = json!({ "data": { "values": [{ "a": "\"; globalThis.x = 1; //" }] } });
        let script = chart_check_script(&chart);
        assert!(script.contains("npm:flint-chart@1.2.1"));
        assert!(script.contains(r#"\"; globalThis.x = 1; //"#));
        assert!(!script.contains(r#"""; globalThis"#));
    }

    #[test]
    fn errors_quote_the_failing_line_of_the_model_code() {
        let code = "const a = 1;\nconst w = font.widthAtSize(\"x\", 12);\n";
        assert_eq!(
            failing_line(code, "    at <anonymous> (grengin:main:2:24)\n").as_deref(),
            Some("2: const w = font.widthAtSize(\"x\", 12);")
        );
        assert_eq!(
            failing_line(code, "    at f (https://esm.sh/x@1.0.0:9:1)\n"),
            None
        );
        assert_eq!(
            failing_line(code, "    at <anonymous> (grengin:main:0:1)\n"),
            None
        );
        assert_eq!(
            failing_line(code, "    at <anonymous> (grengin:main:99:1)\n"),
            None
        );
    }

    #[test]
    fn chart_checks_are_named_after_the_chart() {
        let titled = json!({ "chart_spec": { "chartType": "Bar Chart", "title": " Q4 leads " } });
        assert_eq!(chart_purpose(&titled), "Check \u{201c}Q4 leads\u{201d}");
        let untitled = json!({ "chart_spec": { "chartType": "Donut Chart" } });
        assert_eq!(chart_purpose(&untitled), "Check the donut chart");
        assert_eq!(chart_purpose(&json!({})), "Check the chart");
    }

    #[test]
    fn missing_code_is_invalid_input_without_running() {
        let run = refused(
            CodeRunOutcome::InvalidInput,
            "`code` must be a non-empty string",
        );
        assert_eq!(run.details.outcome, CodeRunOutcome::InvalidInput);
        assert_eq!(run.state, ToolCallState::AppError);
        assert!(run.is_error);
    }

    #[test]
    fn the_model_gets_logs_files_and_errors_but_no_bytes() {
        let details = CodeRunDetails {
            code: None,
            purpose: None,
            outcome: CodeRunOutcome::Ok,
            packages: Vec::new(),
            logs: vec![
                CodeLogLine {
                    level: "log".into(),
                    text: "hello".into(),
                },
                CodeLogLine {
                    level: "warn".into(),
                    text: "careful".into(),
                },
            ],
            logs_truncated: false,
            result: Some(json!({ "rows": 3 })),
            error: None,
            files: vec![GeneratedFile {
                file_id: Uuid::nil(),
                name: "report.docx".into(),
                content_type: "application/zip".into(),
                size: 10,
                updated: false,
            }],
            stats: CodeRunStats::default(),
            limits: limits(),
        };
        let output = model_output(BuiltinTool::RunJs, &details, "x");
        assert_eq!(output["logs"], "hello\n[warn] careful");
        assert_eq!(output["files"][0]["name"], "report.docx");
        assert_eq!(output["result"]["rows"], 3);
        assert!(output["files"][0].get("file_id").is_none());
    }
}
