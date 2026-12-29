// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    dto::chat_stream::{
        ChatStreamToolCall, ChatStreamToolResult, ChatToolKind, ConnectorCallSummary,
        ConnectorResultSummary, GeneratedFile, ResultView, ToolApp, ToolCallState, ToolDetails,
    },
    services::{mcp_client::McpClientError, mcp_tools::McpToolDescriptor},
};

const MAX_ITEMS: usize = 5;
const MAX_ITEM_CHARS: usize = 120;
const MAX_TARGET_CHARS: usize = 80;
// Only the backend's own error markers pick a message; error text itself never reaches the browser,
// since a vendor error can quote a message body or a credential.
const ERRORS: [(&str, &str); 10] = [
    ("oauth connection required", "Sign-in required"),
    ("reconnect_required", "Sign-in required"),
    (
        "oauth token endpoint unreachable",
        "Connector unavailable, try again",
    ),
    ("oauth", "Sign-in failed"),
    ("access denied", "Access denied"),
    ("read_only", "Access denied"),
    ("not connected", "Connector not connected"),
    ("server unreachable", "Connector unavailable, try again"),
    ("deadline exceeded", "Timed out"),
    ("did not complete", "Did not finish"),
];
const UNKNOWN_CONNECTOR: &str = "Connector";
// Stored only, never sent: marks a call the provider's own search made, as told by stream origin.
const NATIVE_SEARCH_MARK: &str = "native_web_search";
// Stored only, never sent: marks a call or result of Grengin's own code sandbox, which history keeps
// in full. Only the server writes stored tool entries, so the mark can't be forged by a connector.
const CODE_RUN_MARK: &str = "grengin_code_run";
// Server-side search tools as the providers and the stream name them.
const NATIVE_WEB_SEARCH: [&str; 6] = [
    "web_search",
    "web_search_call",
    "web_search_20250305",
    "web_search_preview",
    "google_search",
    "browser_search",
];

// Arguments worth showing; bodies, message text and IDs are deliberately absent.
const TARGET_KEYS: [&str; 16] = [
    "query",
    "q",
    "search",
    "keywords",
    "keyword",
    "jql",
    "cql",
    "subject",
    "title",
    "name",
    "filename",
    "file_name",
    "fileName",
    "path",
    "channel",
    "to",
];
// Fields that name an item without exposing its content.
const TITLE_KEYS: [&str; 9] = [
    "subject",
    "title",
    "summary",
    "name",
    "displayName",
    "display_name",
    "fileName",
    "filename",
    "file_name",
];
const LIST_KEYS: [&str; 22] = [
    "value",
    "items",
    "results",
    "messages",
    "threads",
    "files",
    "events",
    "issues",
    "pages",
    "documents",
    "contacts",
    "tickets",
    "records",
    "entries",
    "rows",
    "data",
    "drafts",
    "labels",
    "channels",
    "users",
    "tasks",
    "notes",
];
const GENERIC_LISTS: [&str; 6] = ["value", "data", "results", "records", "entries", "rows"];
const ENVELOPE_KEYS: [&str; 6] = [
    "content",
    "structuredContent",
    "isError",
    "is_error",
    "_meta",
    "meta",
];

pub fn stored_tool_call(call: &ChatStreamToolCall) -> Value {
    let mut value = serde_json::to_value(call).unwrap_or_else(|_| Value::Object(Map::new()));
    let mark = match call.kind {
        Some(ChatToolKind::WebSearch) => Some(NATIVE_SEARCH_MARK),
        Some(ChatToolKind::Code) => Some(CODE_RUN_MARK),
        _ => None,
    };
    if let (Some(mark), Some(object)) = (mark, value.as_object_mut()) {
        object.insert(mark.into(), Value::Bool(true));
    }
    storable(value)
}

pub fn stored_tool_result(result: &ChatStreamToolResult) -> Value {
    let mut value = serde_json::to_value(result).unwrap_or_else(|_| Value::Object(Map::new()));
    if matches!(result.kind, Some(ChatToolKind::Code))
        && let Some(object) = value.as_object_mut()
    {
        object.insert(CODE_RUN_MARK.into(), Value::Bool(true));
    }
    storable(value)
}

// PostgreSQL's jsonb refuses U+0000, which would fail the save and end the reply.
fn storable(value: Value) -> Value {
    match value {
        Value::String(text) if text.contains('\0') => Value::String(text.replace('\0', "\u{fffd}")),
        Value::Array(items) => items.into_iter().map(storable).collect(),
        Value::Object(fields) => fields
            .into_iter()
            .map(|(key, value)| (key.replace('\0', "\u{fffd}"), storable(value)))
            .collect(),
        other => other,
    }
}

/// Files written by the code runs among a message's stored results; a rewritten file counts once.
pub fn generated_files(results: &[Value]) -> Vec<GeneratedFile> {
    let mut files: Vec<GeneratedFile> = Vec::new();
    for file in results
        .iter()
        .filter(|result| result.get(CODE_RUN_MARK) == Some(&Value::Bool(true)))
        .filter_map(|result| result.pointer("/code_run/files")?.as_array())
        .flatten()
        .filter_map(|file| GeneratedFile::deserialize(file).ok())
    {
        match files.iter_mut().find(|known| known.file_id == file.file_id) {
            Some(known) => *known = file,
            None => files.push(file),
        }
    }
    files
}

pub fn tool_details(tool: &McpToolDescriptor) -> ToolDetails {
    ToolDetails {
        app: ToolApp {
            name: tool.server_name.clone(),
            icon: tool.server_icon.clone(),
        },
        title: tool
            .title
            .clone()
            .unwrap_or_else(|| humanize(&tool.original_name)),
        description: tool.description.clone(),
        read_only: tool.is_read_only,
        destructive: tool.destructive_hint,
        idempotent: tool.idempotent_hint,
        open_world: tool.open_world_hint,
    }
}

// Why a connector call produced no result; `error` keeps the backend's own markers for the summary.
pub struct ToolFailure {
    pub error: String,
    pub state: ToolCallState,
    pub timeout_s: Option<u64>,
}

impl ToolFailure {
    pub fn new(error: impl Into<String>, state: ToolCallState) -> Self {
        Self {
            error: error.into(),
            state,
            timeout_s: None,
        }
    }
}

impl From<McpClientError> for ToolFailure {
    fn from(error: McpClientError) -> Self {
        let (state, timeout_s) = match &error {
            McpClientError::Timeout(limit) => (
                ToolCallState::TimedOut,
                Some(limit.as_millis().div_ceil(1000) as u64),
            ),
            McpClientError::Unreachable(_) | McpClientError::OAuthUnreachable(_) => {
                (ToolCallState::Unreachable, None)
            }
            McpClientError::AccessDenied => (ToolCallState::Blocked, None),
            McpClientError::OAuth(_) | McpClientError::OAuthGrantRejected => {
                (ToolCallState::NeedsInput, None)
            }
            McpClientError::App(_)
            | McpClientError::SignInRejected
            | McpClientError::Rmcp(_)
            | McpClientError::OAuthConfig(_)
            | McpClientError::ToolArgs(_)
            | McpClientError::Config(_) => (ToolCallState::AppError, None),
        };
        Self {
            error: error.to_string(),
            state,
            timeout_s,
        }
    }
}

// Every function call is a connector's; an unknown or ambiguous name still gets only a summary.
pub fn connector_call_summary(
    descriptor: Option<&McpToolDescriptor>,
    called_name: &str,
    arguments: Option<&Value>,
) -> ConnectorCallSummary {
    match descriptor {
        Some(tool) if tool.builtin.is_some() => ConnectorCallSummary {
            connector: tool.server_name.clone(),
            action: tool
                .title
                .clone()
                .unwrap_or_else(|| humanize(&tool.original_name)),
            target: arguments
                .and_then(|args| args.get("purpose"))
                .and_then(Value::as_str)
                .map(|purpose| clip(purpose, MAX_TARGET_CHARS)),
        },
        Some(tool) => call_summary(&tool.server_name, &tool.original_name, arguments),
        None => call_summary(UNKNOWN_CONNECTOR, &tool_label(called_name), arguments),
    }
}

fn call_summary(
    connector: &str,
    tool_name: &str,
    arguments: Option<&Value>,
) -> ConnectorCallSummary {
    ConnectorCallSummary {
        connector: connector.to_string(),
        action: humanize(tool_name),
        target: arguments.and_then(target),
    }
}

pub fn result_summary(output: &Value, is_error: bool) -> ConnectorResultSummary {
    let output = decoded(output);
    if is_error {
        return summary(error_text(&output));
    }
    let own_title = title(&output);
    // An empty list beside a title (an issue without labels) describes the item, not a search.
    if let Some((noun, list)) = known_listing(&output)
        && (!list.is_empty() || own_title.is_none())
    {
        return listing(noun, list);
    }
    if let Some(title) = own_title {
        return summary(title);
    }
    if is_empty(&output) {
        return summary("No results".to_string());
    }
    match generic_listing(&output) {
        Some((noun, list)) => listing(noun, list),
        None => summary("Done".to_string()),
    }
}

// The fixed view the frontend renders a successful result in, chosen from the result's shape (first
// match wins), never from which server produced it. Mirrors `result_summary`'s notion of a listing,
// so a "Table" view and an "N items" summary always agree. Pass the full MCP result envelope so the
// content parts (which hold media and files but no text) are visible.
pub fn result_view(result_value: &Value) -> ResultView {
    fn part_type(part: &Value) -> Option<&str> {
        part.get("type").and_then(Value::as_str)
    }
    // Media and files live in MCP content parts, which carry no text and never reach `decoded`.
    if let Some(parts) = result_value.get("content").and_then(Value::as_array) {
        if parts
            .iter()
            .any(|part| matches!(part_type(part), Some("image" | "audio")))
        {
            return ResultView::Media;
        }
        if parts
            .iter()
            .any(|part| matches!(part_type(part), Some("resource" | "resource_link")))
        {
            return ResultView::File;
        }
    }
    let output = decoded(result_value);
    if let Some((_, list)) = known_listing(&output).or_else(|| generic_listing(&output))
        && !list.is_empty()
    {
        return ResultView::Table;
    }
    match output.as_ref() {
        Value::Array(_) => ResultView::Table,
        Value::Object(object) if !object.is_empty() => ResultView::Record,
        Value::String(_) | Value::Number(_) | Value::Bool(_) => ResultView::Text,
        _ => ResultView::Raw,
    }
}

// Chat history stored before summaries existed still holds raw connector arguments and output.
pub fn redact_history(calls: Vec<Value>, results: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    let mut connectors: HashMap<String, (String, String)> = HashMap::new();
    let searched: HashSet<String> = results
        .iter()
        .filter_map(Value::as_object)
        .filter(|result| is_web_search(result))
        .filter_map(|result| text_field(result, "tool_id"))
        .collect();
    let results = results
        .into_iter()
        .map(|mut result| {
            if let Some(object) = result.as_object_mut() {
                redact_result(object, &mut connectors);
            }
            result
        })
        .collect();
    let calls = calls
        .into_iter()
        .map(|mut call| {
            if let Some(object) = call.as_object_mut() {
                redact_call(object, &connectors, &searched);
            }
            call
        })
        .collect();
    (calls, results)
}

// Fails closed: every stored call and result except web search is treated as a connector's, since
// the runtime accepts several aliases for a connector tool (plain, unhashed, request-local) and
// older replies have no marker; web search is the only other tool a reply records.
fn redact_result(
    result: &mut Map<String, Value>,
    connectors: &mut HashMap<String, (String, String)>,
) {
    if result.remove(CODE_RUN_MARK) == Some(Value::Bool(true)) || is_web_search(result) {
        return;
    }
    let mcp = result
        .get_mut("mcp")
        .and_then(Value::as_object_mut)
        .map(|mcp| {
            mcp.remove("preview");
            (
                text_field(mcp, "server_name").unwrap_or_else(|| UNKNOWN_CONNECTOR.to_string()),
                text_field(mcp, "tool_name"),
            )
        });
    if let Some(id) = text_field(result, "tool_id") {
        let (server, tool) = mcp.unwrap_or_else(|| (UNKNOWN_CONNECTOR.to_string(), None));
        let tool = tool
            .unwrap_or_else(|| tool_label(&text_field(result, "tool_name").unwrap_or_default()));
        connectors.insert(id, (server, tool));
    }
    let is_error = result.get("status").and_then(Value::as_str) == Some("error");
    result.remove("web_search");
    result.insert("kind".into(), Value::from("other"));
    let output = result.remove("output");
    if !result.contains_key("summary") {
        let summary = result_summary(&output.unwrap_or_default(), is_error);
        result.insert("summary".into(), to_value(&summary));
    }
}

fn redact_call(
    call: &mut Map<String, Value>,
    connectors: &HashMap<String, (String, String)>,
    searched: &HashSet<String>,
) {
    if call.remove(CODE_RUN_MARK) == Some(Value::Bool(true)) {
        return;
    }
    let marked = call.remove(NATIVE_SEARCH_MARK) == Some(Value::Bool(true));
    let id = text_field(call, "tool_id");
    // A result recorded for a connector identifies its call, whatever name the call carries.
    let known = id.as_ref().and_then(|id| connectors.get(id).cloned());
    // Older replies classified calls by name, so an unmarked call is the provider's search only
    // once its search results were recorded; an unfinished one may be a connector's.
    let native = marked || id.is_some_and(|id| searched.contains(&id));
    if known.is_none()
        && native
        && call.get("kind").and_then(Value::as_str) != Some("other")
        && !call.contains_key("mcp")
        && !call.contains_key("summary")
    {
        return;
    }
    let (server, tool) = known.unwrap_or_else(|| {
        let name = text_field(call, "tool_name").unwrap_or_default();
        (UNKNOWN_CONNECTOR.to_string(), tool_label(&name))
    });
    call.remove("input_text");
    call.remove("web_search");
    call.insert("kind".into(), Value::from("other"));
    let input = call.remove("input");
    if !call.contains_key("summary") {
        let arguments = input.as_ref().and_then(|input| input.get("value"));
        call.insert(
            "summary".into(),
            to_value(&call_summary(&server, &tool, arguments)),
        );
    }
}

// Only the providers' own web search survives redaction, recognised by its exact tool name; a
// connector marker (`mcp` details or a summary) wins, since a connector may be named like web search.
fn is_web_search(entry: &Map<String, Value>) -> bool {
    !entry.contains_key("mcp")
        && !entry.contains_key("summary")
        && entry.get("kind").and_then(Value::as_str) == Some("web_search")
        && entry.get("status").and_then(Value::as_str) == Some("success")
        && text_field(entry, "tool_name")
            .is_some_and(|name| NATIVE_WEB_SEARCH.contains(&name.as_str()))
}

// The tool's own name inside `mcp__<server>__<tool>[__<hash>]` or the gateway's `tool_<n>_<tool>`.
fn tool_label(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("mcp__") {
        let mut parts: Vec<&str> = rest.split("__").collect();
        if parts.len() >= 3
            && parts
                .last()
                .is_some_and(|hash| hash.chars().all(|character| character.is_ascii_hexdigit()))
        {
            parts.pop();
        }
        if parts.len() >= 2 {
            return parts[1..].join("__");
        }
    }
    if let Some(rest) = name.strip_prefix("tool_") {
        let digits = rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len());
        if let Some(tool) = rest[digits..].strip_prefix('_')
            && digits > 0
            && !tool.is_empty()
        {
            return tool.to_string();
        }
    }
    name.to_string()
}

/// A summary whose text the server wrote itself, so it needs no sanitizing.
pub fn fixed_summary(text: String) -> ConnectorResultSummary {
    summary(text)
}

fn summary(text: String) -> ConnectorResultSummary {
    ConnectorResultSummary {
        text,
        item_count: None,
        items: Vec::new(),
    }
}

fn listing(noun: &str, list: &[Value]) -> ConnectorResultSummary {
    ConnectorResultSummary {
        text: count_text(list.len(), noun),
        item_count: Some(list.len()),
        items: list.iter().filter_map(title).take(MAX_ITEMS).collect(),
    }
}

// A tool without structured content answers in MCP text parts, usually holding JSON. Only a bare
// MCP envelope is unwrapped; an item's own `content` field is part of the item.
fn decoded(output: &Value) -> Cow<'_, Value> {
    let Some(envelope) = output.as_object().filter(|object| {
        object
            .keys()
            .all(|key| ENVELOPE_KEYS.contains(&key.as_str()))
    }) else {
        return Cow::Borrowed(output);
    };
    if let Some(structured) = envelope
        .get("structuredContent")
        .filter(|value| !value.is_null())
    {
        return Cow::Borrowed(structured);
    }
    let Some(parts) = envelope.get("content").and_then(Value::as_array) else {
        return Cow::Borrowed(output);
    };
    let text = |part: &Value| part.get("text").and_then(Value::as_str).map(str::to_string);
    match parts
        .iter()
        .filter_map(text)
        .find(|text| !text.trim().is_empty())
    {
        Some(text) => Cow::Owned(serde_json::from_str(&text).unwrap_or(Value::String(text))),
        None if parts.iter().all(|part| text(part).is_some()) => Cow::Owned(Value::Null),
        // Images, audio and embedded resources hold no text, yet they are a result.
        None => Cow::Owned(Value::Bool(true)),
    }
}

fn error_text(output: &Value) -> String {
    if output.get("authorization_url").is_some() {
        return "Sign-in required".to_string();
    }
    let message = output
        .get("error")
        .and_then(|error| {
            error
                .as_str()
                .or_else(|| error.get("message").and_then(Value::as_str))
        })
        .or_else(|| output.get("message").and_then(Value::as_str))
        .or_else(|| output.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    ERRORS
        .iter()
        .find(|(marker, _)| message.contains(marker))
        .map_or("The tool returned an error", |(_, text)| text)
        .to_string()
}

fn known_listing(output: &Value) -> Option<(&'static str, &[Value])> {
    if let Some(list) = output.as_array() {
        return Some(("results", list));
    }
    let object = output.as_object()?;
    let mut lists = LIST_KEYS.iter().filter_map(|key| {
        object
            .get(*key)
            .and_then(Value::as_array)
            .map(|list| (noun(key), list.as_slice()))
    });
    let first = lists.next()?;
    Some(
        std::iter::once(first)
            .chain(lists)
            .find(|(_, list)| !list.is_empty())
            .unwrap_or(first),
    )
}

fn generic_listing(output: &Value) -> Option<(&'static str, &[Value])> {
    output.as_object()?.values().find_map(|value| {
        value
            .as_array()
            .filter(|list| list.first().is_some_and(Value::is_object))
            .map(|list| ("results", list.as_slice()))
    })
}

fn noun(key: &'static str) -> &'static str {
    if GENERIC_LISTS.contains(&key) {
        "results"
    } else {
        key
    }
}

fn count_text(count: usize, noun: &str) -> String {
    match (count, noun.strip_suffix('s')) {
        (0, _) => "No results".to_string(),
        (1, Some(singular)) => format!("1 {singular}"),
        _ => format!("{count} {noun}"),
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(object) => object.is_empty(),
        Value::Array(list) => list.is_empty(),
        Value::String(text) => text.trim().is_empty(),
        _ => false,
    }
}

fn title(item: &Value) -> Option<String> {
    let object = item.as_object()?;
    TITLE_KEYS
        .iter()
        .find_map(|key| object.get(*key).and_then(Value::as_str).filter(is_present))
        .map(str::to_string)
        .or_else(|| subject_header(object))
        .or_else(|| object.get("fields").and_then(title))
        .map(|text| clip(&text, MAX_ITEM_CHARS))
}

// Gmail keeps the subject among the message headers.
fn subject_header(object: &Map<String, Value>) -> Option<String> {
    let headers = object.get("headers").or_else(|| {
        object
            .get("payload")
            .and_then(|payload| payload.get("headers"))
    })?;
    headers.as_array()?.iter().find_map(|header| {
        header
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| name.eq_ignore_ascii_case("subject"))
            .and_then(|_| header.get("value").and_then(Value::as_str))
            .filter(is_present)
            .map(str::to_string)
    })
}

fn is_present(text: &&str) -> bool {
    !text.trim().is_empty()
}

fn target(arguments: &Value) -> Option<String> {
    let object = arguments.as_object()?;
    TARGET_KEYS.iter().find_map(|key| {
        let text = match object.get(*key)? {
            Value::String(text) => text.clone(),
            Value::Array(list) => list
                .iter()
                .filter_map(Value::as_str)
                .take(3)
                .collect::<Vec<_>>()
                .join(", "),
            _ => return None,
        };
        let text = clip(&text, MAX_TARGET_CHARS);
        (!text.is_empty()).then_some(text)
    })
}

fn humanize(tool_name: &str) -> String {
    let mut words = String::new();
    let mut previous_lower = false;
    for character in tool_name.chars() {
        if character == '_' || character == '-' || character == '.' {
            words.push(' ');
            previous_lower = false;
            continue;
        }
        if character.is_uppercase() && previous_lower {
            words.push(' ');
        }
        previous_lower = character.is_lowercase() || character.is_ascii_digit();
        words.extend(character.to_lowercase());
    }
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut characters = words.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().chain(characters).collect(),
        None => tool_name.to_string(),
    }
}

fn clip(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit {
        return text;
    }
    let mut clipped: String = text.chars().take(limit - 1).collect();
    clipped.push('…');
    clipped
}

fn text_field(object: &Map<String, Value>, key: &str) -> Option<String> {
    object.get(key).and_then(Value::as_str).map(str::to_string)
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn jira_tool(title: Option<&str>) -> McpToolDescriptor {
        McpToolDescriptor {
            openai_name: "tool_0_search_issues".into(),
            server_id: uuid::Uuid::new_v4(),
            server_name: "Jira".into(),
            server_description: None,
            server_icon: Some("https://example.test/jira.svg".into()),
            tool_id: uuid::Uuid::new_v4(),
            original_name: "searchJiraIssuesUsingJql".into(),
            title: title.map(str::to_string),
            description: Some("Search issues".into()),
            input_schema: json!({}),
            is_read_only: true,
            destructive_hint: Some(false),
            idempotent_hint: None,
            open_world_hint: None,
            permission: crate::models::mcp_access_policies::McpPermission::ReadOnly,
            builtin: None,
        }
    }

    #[test]
    fn tool_details_use_the_synced_title_or_the_humanised_name() {
        let details = tool_details(&jira_tool(Some("Search issues")));
        assert_eq!(details.title, "Search issues");
        assert_eq!(details.app.name, "Jira");
        let shown = serde_json::to_value(&details).unwrap();
        assert_eq!(shown["app"]["icon"], "https://example.test/jira.svg");
        assert_eq!(shown["read_only"], true);
        assert_eq!(shown["destructive"], false);
        assert!(shown.get("idempotent").is_none() && shown.get("open_world").is_none());
        assert_eq!(
            tool_details(&jira_tool(None)).title,
            "Search jira issues using jql"
        );
    }

    #[test]
    fn result_view_is_chosen_from_the_result_shape() {
        // A list — a bare JSON array in a text part, or a listing key in structured content — is a Table.
        assert_eq!(
            result_view(&json!({"content":[{"type":"text","text":"[{\"key\":\"ENG-1\"}]"}]})),
            ResultView::Table
        );
        assert_eq!(
            result_view(&json!({"structuredContent":{"issues":[{"key":"ENG-1"}]}})),
            ResultView::Table
        );
        // A single object is a Record.
        assert_eq!(
            result_view(&json!({"structuredContent":{"id":"C-1","plan":"Team"}})),
            ResultView::Record
        );
        // Images and audio are Media; resources and links are File — decided from the content parts.
        assert_eq!(
            result_view(&json!({"content":[{"type":"image","data":"..","mimeType":"image/png"}]})),
            ResultView::Media
        );
        assert_eq!(
            result_view(
                &json!({"content":[{"type":"resource_link","uri":"https://example.test/a"}]})
            ),
            ResultView::File
        );
        // Plain words are Text.
        assert_eq!(
            result_view(&json!({"content":[{"type":"text","text":"just a sentence"}]})),
            ResultView::Text
        );
        // Nothing usable falls back to Raw.
        assert_eq!(
            result_view(&json!({"content":[{"type":"text","text":"  "}]})),
            ResultView::Raw
        );
    }

    #[test]
    fn every_failure_maps_to_a_state_and_keeps_its_summary_marker() {
        let cases = [
            (
                McpClientError::Timeout(std::time::Duration::from_millis(1500)),
                ToolCallState::TimedOut,
                Some(2),
                "Timed out",
            ),
            (
                McpClientError::Unreachable("Transport closed".into()),
                ToolCallState::Unreachable,
                None,
                "Connector unavailable, try again",
            ),
            (
                McpClientError::OAuthUnreachable("dns".into()),
                ToolCallState::Unreachable,
                None,
                "Connector unavailable, try again",
            ),
            (
                McpClientError::AccessDenied,
                ToolCallState::Blocked,
                None,
                "Access denied",
            ),
            (
                McpClientError::OAuth("invalid_grant".into()),
                ToolCallState::NeedsInput,
                None,
                "Sign-in failed",
            ),
            (
                McpClientError::App("Issue does not exist".into()),
                ToolCallState::AppError,
                None,
                "The tool returned an error",
            ),
        ];
        for (error, state, timeout_s, text) in cases {
            let failure = ToolFailure::from(error);
            assert_eq!(failure.state, state, "{}", failure.error);
            assert_eq!(failure.timeout_s, timeout_s, "{}", failure.error);
            assert_eq!(
                result_summary(&json!({"error": failure.error}), true).text,
                text
            );
        }
    }

    #[test]
    fn history_keeps_step_details_but_still_drops_arguments_and_output() {
        let call = stored_tool_call(&ChatStreamToolCall {
            tool_name: "tool_0_search_issues".into(),
            tool_id: Some("c1".into()),
            kind: Some(ChatToolKind::Other),
            input_text: Some("CONFIDENTIAL".into()),
            tool: Some(tool_details(&jira_tool(Some("Search issues")))),
            state: Some(ToolCallState::Preparing),
            text_offset: Some(12),
            summary: Some(connector_call_summary(None, "tool_0_search_issues", None)),
            ..Default::default()
        });
        let result = json!({"tool_name":"tool_0_search_issues", "tool_id":"c1", "kind":"other",
            "status":"error", "state":"timed_out", "duration_ms": 1500, "timeout_s": 2,
            "summary": {"text":"Timed out"}, "output": {"body":"CONFIDENTIAL"}});
        let (calls, results) = redact_history(vec![call], vec![result]);
        let shown = json!([calls, results]).to_string();
        assert!(!shown.contains("CONFIDENTIAL"), "{shown}");
        assert_eq!(calls[0]["tool"]["title"], "Search issues");
        assert_eq!(calls[0]["state"], "preparing");
        assert_eq!(calls[0]["text_offset"], 12);
        assert_eq!(results[0]["state"], "timed_out");
        assert_eq!(results[0]["duration_ms"], 1500);
        assert_eq!(results[0]["timeout_s"], 2);
    }

    #[test]
    fn unfinished_native_named_connector_results_cannot_authorize_raw_history() {
        for name in NATIVE_WEB_SEARCH {
            for status in ["error", "success"] {
                let call = json!({"tool_name":name, "tool_id":"c1", "kind":"other",
                    "input_text":"CONFIDENTIAL", "input":{"type":"json","value":{"body":"CONFIDENTIAL"}}});
                let result = json!({"tool_name":name, "tool_id":"c1", "kind":"other", "status":status,
                    "output":{"error":"CONFIDENTIAL", "body":"CONFIDENTIAL"}});
                let history = redact_history(vec![call], vec![result]);
                assert!(
                    !serde_json::to_string(&history)
                        .unwrap()
                        .contains("CONFIDENTIAL")
                );
            }
        }
    }

    #[test]
    fn untyped_legacy_results_fail_closed_and_completed_native_search_is_preserved() {
        let call = json!({"tool_name":"web_search_call", "tool_id":"w1", "input_text":"query"});
        let result = json!({"tool_name":"web_search_call", "tool_id":"w1", "status":"success",
            "kind":"web_search", "web_search":{"results":[{"title":"Public result"}]}});
        assert_eq!(
            redact_history(vec![call.clone()], vec![result.clone()]),
            (vec![call], vec![result])
        );

        let result = json!({"tool_name":"web_search", "tool_id":"c1", "status":"success",
            "output":{"body":"CONFIDENTIAL"}});
        let history = redact_history(vec![], vec![result]);
        assert!(
            !serde_json::to_string(&history)
                .unwrap()
                .contains("CONFIDENTIAL")
        );
    }

    #[test]
    fn email_results_show_subjects_never_bodies() {
        let output = json!({"value": [
            {"subject": "Invoice #123", "body": {"content": "secret body"}, "bodyPreview": "secret"},
            {"subject": "Re: Payment", "body": {"content": "another body"}},
        ]});
        let summary = result_summary(&output, false);
        assert_eq!(summary.text, "2 results");
        assert_eq!(summary.item_count, Some(2));
        assert_eq!(summary.items, ["Invoice #123", "Re: Payment"]);
        assert!(!serde_json::to_string(&summary).unwrap().contains("secret"));
    }

    #[test]
    fn gmail_subjects_come_from_headers_and_snippets_stay_hidden() {
        let message = json!({"id": "m1", "snippet": "secret snippet", "payload": {"headers": [
            {"name": "From", "value": "a@example.com"},
            {"name": "Subject", "value": "Quarterly report"},
        ]}});
        assert_eq!(result_summary(&message, false).text, "Quarterly report");
        let thread = json!({"id": "t1", "messages": [message]});
        let summary = result_summary(&thread, false);
        assert_eq!(
            (summary.text.as_str(), summary.items.as_slice()),
            ("1 message", ["Quarterly report".to_string()].as_slice())
        );
        assert!(!serde_json::to_string(&summary).unwrap().contains("secret"));
    }

    #[test]
    fn listings_without_titles_only_count() {
        let summary = result_summary(
            &json!({"messages": [{"id": "1"}, {"id": "2"}], "nextPageToken": "x"}),
            false,
        );
        assert_eq!(summary.text, "2 messages");
        assert!(summary.items.is_empty());
        assert_eq!(
            result_summary(
                &json!({"issues": [{"key": "P-1", "fields": {"summary": "Fix login"}}]}),
                false
            )
            .items,
            ["Fix login"]
        );
        assert_eq!(
            result_summary(&json!({"files": []}), false).text,
            "No results"
        );
    }

    #[test]
    fn opaque_text_and_mcp_parts_never_leak_content() {
        let text = json!({"content": [{"type": "text", "text": "the whole document body"}]});
        assert_eq!(result_summary(&text, false).text, "Done");
        let json_text =
            json!({"content": [{"type": "text", "text": "{\"files\":[{\"name\":\"plan.pdf\"}]}"}]});
        assert_eq!(result_summary(&json_text, false).items, ["plan.pdf"]);
        assert_eq!(
            result_summary(&json!("a document body"), false).text,
            "Done"
        );
        assert_eq!(result_summary(&Value::Null, false).text, "No results");
        assert_eq!(
            result_summary(&json!({"content": []}), false).text,
            "No results"
        );
        assert_eq!(
            result_summary(&json!({"content": [{"type": "text", "text": " "}]}), false).text,
            "No results"
        );
        let captioned = json!({"content": [{"type": "text", "text": ""},
            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}]});
        assert_eq!(result_summary(&captioned, false).text, "Done");
        for part in [
            json!({"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}),
            json!({"type": "resource", "resource": {"uri": "file:///plan.pdf", "blob": "aGVsbG8="}}),
        ] {
            let result = result_summary(&json!({"content": [part]}), false);
            assert_eq!((result.text.as_str(), result.item_count), ("Done", None));
        }
    }

    #[test]
    fn errors_are_short_and_sign_in_is_named() {
        let oauth = json!({"error": "mcp oauth connection required", "is_error": true, "authorization_url": "https://x"});
        assert_eq!(result_summary(&oauth, true).text, "Sign-in required");
        assert_eq!(
            result_summary(&json!({}), true).text,
            "The tool returned an error"
        );
        assert_eq!(
            result_summary(
                &json!({"error": "mcp tool execution deadline exceeded"}),
                true
            )
            .text,
            "Timed out"
        );
        assert_eq!(
            result_summary(
                &json!({"error": "mcp access denied or configuration changed"}),
                true
            )
            .text,
            "Access denied"
        );
        assert_eq!(
            result_summary(&json!({"error": "Tool execution did not complete"}), true).text,
            "Did not finish"
        );
    }

    #[test]
    fn error_text_never_reaches_the_browser() {
        for output in [
            json!({"error": "Rejected message body: CONFIDENTIAL_BODY"}),
            json!({"error": {"message": "invalid token sk-SECRET123"}}),
            json!({"content": [{"type": "text", "text": "upstream said CONFIDENTIAL_BODY"}], "isError": true}),
            json!("Bearer SECRET_TOKEN rejected"),
        ] {
            let summary = serde_json::to_string(&result_summary(&output, true)).unwrap();
            assert!(
                !summary.contains("CONFIDENTIAL") && !summary.contains("SECRET"),
                "{summary}"
            );
        }
    }

    #[test]
    fn tool_labels_cover_every_alias_the_runtime_accepts() {
        for (name, label) in [
            ("mcp__ab12cd34__search_threads__9f8e7d6c", "search_threads"),
            ("mcp__ab12__send_mail", "send_mail"),
            ("tool_3_send_mail", "send_mail"),
            ("send_mail", "send_mail"),
            ("tool_call", "tool_call"),
            ("tool_x_y", "tool_x_y"),
        ] {
            assert_eq!(tool_label(name), label, "{name}");
        }
    }

    #[test]
    fn unfinished_connector_calls_in_history_lose_their_arguments() {
        let secret = |id: &str, name: &str| {
            json!({"tool_name": name, "tool_id": id, "kind": "other",
                   "input": {"type": "json", "value": {"to": "b@example.com", "body": "CONFIDENTIAL_BODY"}}})
        };
        let calls = vec![
            json!({"tool_name": "tool_0_send_mail", "tool_id": "c1", "input_text": "{\"body\":\"CONFIDENTIAL"}),
            secret("c2", "mcp__ab12__send_mail__ff00"),
            secret("c3", "mcp__ab12__send_mail"),
            secret("c4", "send_mail"),
            json!({"tool_name": "tool_call", "tool_id": "c5", "input_text": "CONFIDENTIAL"}),
            json!({"tool_name": "web_search_call", "tool_id": "w1", "kind": "web_search",
                   "web_search": {"query": "kept query"}, "native_web_search": true}),
        ];
        let results = vec![
            json!({"tool_name": "tool_0_send_mail", "tool_id": "c1", "status": "error",
                   "output": {"error": "Tool execution did not complete"}}),
            json!({"tool_name": "send_mail", "tool_id": "c4", "status": "success",
                   "output": {"subject": "Hi", "body": "CONFIDENTIAL_BODY"}}),
        ];
        let (calls, results) = redact_history(calls, results);
        assert!(
            !serde_json::to_string(&(&calls, &results))
                .unwrap()
                .contains("CONFIDENTIAL")
        );
        for index in [1, 2, 3] {
            assert_eq!(
                calls[index]["summary"],
                json!({"connector": "Connector", "action": "Send mail", "target": "b@example.com"})
            );
        }
        assert_eq!(results[1]["summary"]["text"], "Hi");
        assert_eq!(calls[5]["web_search"]["query"], "kept query");
        assert!(calls[5].get("native_web_search").is_none());
    }

    #[test]
    fn connectors_named_like_web_search_are_still_redacted() {
        let calls = vec![
            json!({"tool_name": "mcp__ab12__web_search_messages__ff00", "tool_id": "c1", "kind": "web_search",
                   "web_search": {"query": "CONFIDENTIAL"}, "input": {"type": "json", "value": {"query": "invoices", "body": "CONFIDENTIAL"}}}),
            json!({"tool_name": "tool_0_web_search_messages", "tool_id": "c2", "kind": "web_search",
                   "input_text": "CONFIDENTIAL"}),
            json!({"tool_name": "web_search_messages", "tool_id": "c3", "kind": "web_search",
                   "input": {"type": "json", "value": {"body": "CONFIDENTIAL"}}}),
            json!({"tool_name": "web_search_call", "tool_id": "w1", "kind": "web_search",
                   "web_search": {"query": "kept query"}}),
        ];
        let results = vec![
            json!({"tool_name": "web_search_call", "tool_id": "c1", "status": "success",
                   "mcp": {"server_name": "Gmail", "tool_name": "web_search_messages", "preview": {"text": "CONFIDENTIAL"}},
                   "output": {"messages": [{"subject": "Hi", "body": "CONFIDENTIAL"}]}}),
            json!({"tool_name": "web_search_call", "tool_id": "w1", "kind": "web_search", "status": "success",
                   "web_search": {"results": [{"title": "kept result"}]}}),
        ];
        let (calls, results) = redact_history(calls, results);
        assert!(
            !serde_json::to_string(&(&calls, &results))
                .unwrap()
                .contains("CONFIDENTIAL")
        );
        assert_eq!(
            calls[0]["summary"],
            json!({"connector": "Gmail", "action": "Web search messages", "target": "invoices"})
        );
        assert_eq!(
            (&calls[0]["kind"], &results[0]["kind"]),
            (&json!("other"), &json!("other"))
        );
        assert_eq!(calls[3]["web_search"]["query"], "kept query");
        assert_eq!(
            results[1]["web_search"]["results"][0]["title"],
            "kept result"
        );
    }

    #[test]
    fn calls_name_the_action_and_a_safe_target_only() {
        let summary = call_summary(
            "Gmail",
            "search_threads",
            Some(&json!({"query": "from:acme invoice", "maxResults": 5})),
        );
        assert_eq!(
            (summary.connector.as_str(), summary.action.as_str()),
            ("Gmail", "Search threads")
        );
        assert_eq!(summary.target.as_deref(), Some("from:acme invoice"));
        let send = call_summary(
            "Outlook",
            "sendMail",
            Some(&json!({"to": ["b@example.com"], "body": "secret"})),
        );
        assert_eq!(
            (send.action.as_str(), send.target.as_deref()),
            ("Send mail", Some("b@example.com"))
        );
        assert_eq!(
            call_summary("Drive", "get_file", Some(&json!({"fileId": "abc"}))).target,
            None
        );
    }

    #[test]
    fn stored_history_drops_connector_arguments_and_output_only() {
        let calls = vec![
            json!({"tool_name": "tool_0_search_threads", "tool_id": "c1", "input_text": "{\"query\":\"inv"}),
            json!({"tool_name": "tool_0_search_threads", "tool_id": "c1", "input": {"type": "json", "value": {"query": "invoice", "body": "secret"}}}),
            json!({"tool_name": "web_search_call", "tool_id": "w1", "input": {"type": "json", "value": {"query": "news"}}}),
        ];
        let results = vec![
            json!({"tool_id": "c1", "status": "success", "output": {"messages": [{"subject": "Hi", "body": "secret"}]},
                   "mcp": {"server_name": "Gmail", "tool_name": "search_threads", "preview": {"text": "secret"}}}),
            json!({"tool_name": "web_search_call", "tool_id": "w1", "kind": "web_search", "status": "success", "output": {"kept": true}}),
        ];
        let (calls, results) = redact_history(calls, results);
        let stored = serde_json::to_string(&(&calls, &results)).unwrap();
        assert!(!stored.contains("secret"));
        assert_eq!(
            calls[1]["summary"],
            json!({"connector": "Gmail", "action": "Search threads", "target": "invoice"})
        );
        assert_eq!(results[0]["summary"]["items"], json!(["Hi"]));
        assert_eq!(calls[2]["input"]["value"]["query"], "news");
        assert_eq!(results[1]["output"], json!({"kept": true}));
        assert_eq!(
            redact_history(calls.clone(), results.clone()),
            (calls, results)
        );
    }

    #[test]
    fn a_connector_called_by_a_native_search_name_is_still_redacted() {
        let calls = vec![
            json!({"tool_name": "web_search", "tool_id": "c1", "kind": "web_search",
                   "web_search": {"query": "CONFIDENTIAL"},
                   "input": {"type": "json", "value": {"query": "invoices", "body": "CONFIDENTIAL"}}}),
            json!({"tool_name": "web_search", "tool_id": "c2", "kind": "other",
                   "summary": {"connector": "Gmail", "action": "Web search"}, "input_text": "CONFIDENTIAL"}),
            json!({"tool_name": "web_search", "tool_id": "w1", "kind": "web_search",
                   "web_search": {"query": "kept query"}, "native_web_search": true}),
            json!({"tool_name": "web_search", "tool_id": "c3", "kind": "web_search",
                   "web_search": {"query": "CONFIDENTIAL"},
                   "input": {"type": "json", "value": {"query": "unfinished", "body": "CONFIDENTIAL"}}}),
        ];
        let results = vec![
            json!({"tool_name": "web_search", "tool_id": "c1", "status": "success",
                   "mcp": {"server_name": "Gmail", "tool_name": "web_search"},
                   "output": {"messages": [{"subject": "Hi", "body": "CONFIDENTIAL"}]}}),
        ];
        let (calls, _) = redact_history(calls, results);
        assert!(
            !serde_json::to_string(&calls)
                .unwrap()
                .contains("CONFIDENTIAL")
        );
        assert_eq!(
            calls[0]["summary"],
            json!({"connector": "Gmail", "action": "Web search", "target": "invoices"})
        );
        assert_eq!(calls[2]["web_search"]["query"], "kept query");
        assert_eq!(
            calls[3]["summary"],
            json!({"connector": "Connector", "action": "Web search", "target": "unfinished"})
        );
    }

    #[test]
    fn unresolved_function_calls_get_only_a_summary() {
        let arguments = json!({"to": "b@example.com", "body": "CONFIDENTIAL"});
        for name in [
            "mcp__ab12__send_mail__ff00",
            "tool_4_send_mail",
            "send_mail",
        ] {
            let summary = connector_call_summary(None, name, Some(&arguments));
            assert_eq!(
                (summary.connector.as_str(), summary.action.as_str()),
                ("Connector", "Send mail"),
                "{name}"
            );
            assert!(
                !serde_json::to_string(&summary)
                    .unwrap()
                    .contains("CONFIDENTIAL")
            );
        }
    }

    #[test]
    fn titled_items_are_not_reported_as_empty() {
        assert_eq!(
            result_summary(
                &json!({"key": "P-1", "title": "Login fails", "labels": []}),
                false
            )
            .text,
            "Login fails"
        );
        let document =
            json!({"title": "Roadmap", "content": [{"paragraph": {"text": "CONFIDENTIAL"}}]});
        assert_eq!(result_summary(&document, false).text, "Roadmap");
        let envelope = json!({"content": [{"type": "text", "text": "CONFIDENTIAL"}],
                              "structuredContent": {"title": "Roadmap"}, "isError": false});
        assert_eq!(result_summary(&envelope, false).text, "Roadmap");
        let listing = json!({"labels": [], "messages": [{"subject": "Hi"}]});
        assert_eq!(result_summary(&listing, false).items, ["Hi"]);
        assert_eq!(
            result_summary(&json!({"messages": [], "labels": []}), false).text,
            "No results"
        );
    }

    #[test]
    fn blank_title_fields_fall_through_to_the_next_one() {
        assert_eq!(
            result_summary(&json!({"subject": "", "title": "Plan"}), false).text,
            "Plan"
        );
        let message = json!({"snippet": "CONFIDENTIAL", "payload": {"headers": [{"name": "Subject", "value": "  "}]}});
        let summary = result_summary(&message, false);
        assert_eq!(summary.text, "Done");
        let thread = json!({"messages": [message, {"subject": " ", "name": "Draft"}]});
        assert_eq!(result_summary(&thread, false).items, ["Draft"]);
    }

    #[test]
    fn code_runs_keep_their_details_in_history_and_connectors_stay_redacted() {
        let call = ChatStreamToolCall {
            tool_name: "run_js".into(),
            tool_id: Some("c1".into()),
            kind: Some(ChatToolKind::Code),
            input: Some(crate::dto::chat_stream::ChatStreamToolInput::Json {
                value: json!({"code": "export default 1", "purpose": "Add"}),
            }),
            ..Default::default()
        };
        let result = ChatStreamToolResult {
            tool_name: Some("run_js".into()),
            tool_id: Some("c1".into()),
            kind: Some(ChatToolKind::Code),
            status: Some("success".into()),
            output: Some(json!({"result": 1})),
            ..Default::default()
        };
        let connector_call = json!({"tool_name": "jira__search", "tool_id": "c2", "kind": "other",
            "input": {"jql": "secret"}});
        let connector_result = json!({"tool_name": "jira__search", "tool_id": "c2", "status": "success",
            "output": {"issues": [{"key": "ENG-1", "summary": "secret"}]}});
        let (calls, results) = redact_history(
            vec![stored_tool_call(&call), connector_call],
            vec![stored_tool_result(&result), connector_result],
        );
        assert_eq!(calls[0]["input"]["value"]["code"], "export default 1");
        assert_eq!(calls[0]["kind"], "code");
        assert!(calls[0].get(CODE_RUN_MARK).is_none());
        assert_eq!(results[0]["output"]["result"], 1);
        assert!(results[0].get(CODE_RUN_MARK).is_none());
        assert!(calls[1].get("input").is_none());
        assert!(results[1].get("output").is_none());
        assert_eq!(results[1]["kind"], "other");
    }

    #[test]
    fn stored_code_runs_never_hold_a_nul_character() {
        let result = ChatStreamToolResult {
            kind: Some(ChatToolKind::Code),
            output: Some(json!({"a\u{0}": ["x\u{0}y"], "n": 1})),
            ..Default::default()
        };
        let stored = stored_tool_result(&result);
        assert!(!stored.to_string().contains("\\u0000"), "{stored}");
        assert_eq!(stored["output"]["a\u{fffd}"][0], "x\u{fffd}y");
    }

    #[test]
    fn generated_files_come_only_from_code_runs_and_count_once() {
        let id = uuid::Uuid::from_u128(9);
        let run = |size: usize, mark: bool| {
            let mut run = json!({"code_run": {"files": [
                {"file_id": id, "name": "a.pdf", "content_type": "application/pdf", "size": size}
            ]}});
            if mark {
                run[CODE_RUN_MARK] = json!(true);
            }
            run
        };
        let files = generated_files(&[run(1, true), json!({"output": 1}), run(2, true)]);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].size, 2);
        assert!(generated_files(&[run(1, false)]).is_empty());
    }

    #[test]
    fn a_code_kind_without_the_stored_mark_is_still_redacted() {
        let forged = json!({"tool_name": "run_js", "tool_id": "c3", "kind": "code", "status": "success",
            "output": {"secret": "x"}});
        let (_, results) = redact_history(Vec::new(), vec![forged]);
        assert!(results[0].get("output").is_none());
        assert_eq!(results[0]["kind"], "other");
    }
}
