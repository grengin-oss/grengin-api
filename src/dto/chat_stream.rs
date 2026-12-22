// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    dto::files::File,
    models::messages::{ChatRole, StopReason},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

// Sent before `done` when an assistant reply stopped before it finished.
#[derive(Serialize, ToSchema)]
pub struct ResponseStopped {
    pub message_id: Uuid,
    pub stop_reason: StopReason,
}

#[derive(Serialize, ToSchema)]
pub struct ActiveSkillInfo {
    pub id: Uuid,
    pub identifier: String,
    pub name: String,
    pub avatar: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct SkillsActivePayload {
    pub skills: Vec<ActiveSkillInfo>,
}

#[derive(Serialize, ToSchema)]
pub struct ArtifactSavedPayload {
    pub id: Uuid,
    pub file_id: Uuid,
    pub title: String,
    pub content_type: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BudgetWarningPayload {
    pub department_id: Uuid,
    pub budget_available: String,
    pub action: &'static str,
    pub message: String,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChatStreamEvents {
    Conversation,
    Skills,
    MessageStart,
    Delta,
    MessageEnd,
    Event,
    ToolCall,
    ToolStatus,
    ToolResult,
    Cancelled,
    Done,
    #[serde(rename = "artifact_start")]
    ArtifactStart,
    #[serde(rename = "artifact_delta")]
    ArtifactDelta,
    #[serde(rename = "artifact_end")]
    ArtifactEnd,
    #[serde(rename = "artifact_saved")]
    ArtifactSaved,
    #[serde(rename = "budget_warning")]
    DepartmentBudgetWarning,
    #[serde(rename = "ai_error")]
    AiError,
    #[serde(rename = "image_generated")]
    ImageGenerated,
    #[serde(rename = "stream_finished")]
    StreamFinished,
    #[serde(rename = "response_stopped")]
    ResponseStopped,
}

impl ChatStreamEvents {
    pub fn to_string(&self) -> String {
        serde_json::to_string(self).unwrap()
    }
}

#[derive(Default, Serialize, ToSchema, IntoParams)]
pub struct ChatStream {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    #[serde(rename = "text", skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_message_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_new: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<ChatStreamEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<ChatStreamToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_result: Option<ChatStreamToolResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_status: Option<ChatStreamToolStatus>,
}

impl ChatStream {
    pub fn to_string(&self) -> String {
        serde_json::to_string(self).unwrap()
    }
}

#[derive(Serialize, ToSchema, IntoParams)]
pub struct ChatStreamEvent {
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<ChatStreamPayload>,
}

#[derive(Default, Serialize, ToSchema, IntoParams)]
pub struct ChatStreamToolCall {
    pub tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<ChatStreamToolInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ChatToolKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search: Option<ChatStreamWebSearchAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<ConnectorCallSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolDetails>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<ToolCallState>,
    // UTF-16 code units of reply text streamed before this call, so steps interleave with text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_offset: Option<usize>,
}

#[derive(Default, Serialize, ToSchema, IntoParams)]
pub struct ChatStreamToolResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp: Option<crate::dto::connector_console::McpToolResultDetails>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ChatToolKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub output: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search: Option<ChatStreamWebSearchResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<ConnectorResultSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<ToolCallState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_run: Option<CodeRunDetails>,
}

// Everything a code step shows for inspection: unlike connector output, this is our own sandbox's
// run of model-written code, so it is kept in full (within the sandbox caps).
#[derive(Serialize, ToSchema)]
pub struct CodeRunDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    pub outcome: CodeRunOutcome,
    pub packages: Vec<CodePackage>,
    pub logs: Vec<CodeLogLine>,
    pub logs_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<CodeRunError>,
    pub files: Vec<GeneratedFile>,
    pub stats: CodeRunStats,
    pub limits: CodeRunLimits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CodeRunOutcome {
    Ok,
    ScriptError,
    TimedOut,
    OutOfMemory,
    LimitExceeded,
    PackageRefused,
    Crashed,
    Unavailable,
    InvalidInput,
}

#[derive(Serialize, ToSchema)]
pub struct CodePackage {
    pub url: String,
    pub sha256: String,
    pub bytes: usize,
    pub cached: bool,
}

#[derive(Serialize, ToSchema)]
pub struct CodeLogLine {
    pub level: String,
    pub text: String,
}

#[derive(Serialize, ToSchema)]
pub struct CodeRunError {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct GeneratedFile {
    pub file_id: Uuid,
    pub name: String,
    pub content_type: String,
    pub size: usize,
    /// The run rewrote a file an earlier run in the same reply had written; the id is unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub updated: bool,
}

#[derive(Default, Serialize, ToSchema)]
pub struct CodeRunStats {
    pub wall_ms: u64,
    pub run_ms: u64,
    pub memory_used_bytes: u64,
    pub modules: usize,
    pub module_bytes: usize,
    pub timers_fired: usize,
}

#[derive(Serialize, ToSchema)]
pub struct CodeRunLimits {
    pub wall_ms: u64,
    pub cpu_ms: u64,
    pub memory_bytes: usize,
    pub max_files: usize,
    pub max_file_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallState {
    Preparing,
    Running,
    Done,
    AppError,
    Unreachable,
    TimedOut,
    Blocked,
    NeedsInput,
    Stopped,
}

#[derive(Serialize, ToSchema)]
pub struct ChatStreamToolStatus {
    pub tool_id: String,
    pub state: ToolCallState,
}

// The same shape for every connector, built from the synced tool and its server.
#[derive(Debug, PartialEq, Serialize, ToSchema)]
pub struct ToolDetails {
    pub app: ToolApp,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub read_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world: Option<bool>,
}

#[derive(Debug, PartialEq, Serialize, ToSchema)]
pub struct ToolApp {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

// What the user sees of a connector call; its arguments stay server-side.
#[derive(Serialize, ToSchema)]
pub struct ConnectorCallSummary {
    pub connector: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

// What the user sees of a connector result, e.g. email subjects but never bodies.
#[derive(Serialize, ToSchema)]
pub struct ConnectorResultSummary {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_count: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
}

// Sent once per connector per reply when the model tries to use a connector whose sign-in stopped
// working; the frontend shows its reconnect prompt.
#[derive(Serialize, ToSchema)]
pub struct McpReconnectRequiredEvent {
    pub text: String,
    pub server_id: Uuid,
    pub server_name: String,
    pub tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Serialize, ToSchema, IntoParams)]
pub struct ChatStreamPayload {
    #[schema(value_type = Object)]
    pub value: serde_json::Value,
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChatToolKind {
    WebSearch,
    Code,
    Other,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatStreamToolInput {
    Text {
        text: String,
    },
    Json {
        #[schema(value_type = Object)]
        value: serde_json::Value,
    },
}

#[derive(Clone, Serialize, ToSchema, IntoParams)]
pub struct ChatStreamWebSearchAction {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queries: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema, IntoParams, Clone)]
pub struct ChatStreamWebSearchResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queries: Option<Vec<String>>,
    pub results: Vec<ChatStreamWebSearchResultItem>,
}

#[derive(Serialize, ToSchema, IntoParams, Clone)]
pub struct ChatStreamWebSearchResultItem {
    pub title: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_age: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Deserialize, ToSchema, IntoParams)]
pub struct ChatInput {
    pub provider: String,
    pub model_name: String,
    pub config: Option<serde_json::Value>,
    #[serde(default)]
    pub web_search: bool,
    pub selected_tools: Option<Vec<String>>,
    pub selected_mcp_servers: Option<Vec<Uuid>>,
    pub selected_skills: Option<Vec<Uuid>>,
    pub conversation_id: Option<Uuid>,
    // Links a readable project to the conversation (once) before the turn, so even a new chat's
    // first message gets the project's instructions and sources.
    pub project_id: Option<Uuid>,
    pub messages: Vec<MessageRequest>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub image_count: Option<u8>,
}

#[derive(Deserialize, ToSchema, IntoParams)]
pub struct ResumeStreamQuery {
    #[param(example = 42)]
    pub after: Option<u64>,
}

#[derive(Deserialize, ToSchema, IntoParams)]
pub struct MessageRequest {
    pub role: ChatRole,
    pub content: String,
    pub files: Vec<File>,
}

#[cfg(test)]
mod tests {
    use super::{ChatInput, ChatStream};
    use uuid::Uuid;

    #[test]
    fn project_id_is_optional_on_the_stream_request() {
        let input = |extra: serde_json::Value| {
            let mut body = serde_json::json!({
                "provider": "openai", "model_name": "gpt-test", "messages": []
            });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<ChatInput>(body).unwrap()
        };
        assert_eq!(input(serde_json::json!({})).project_id, None);
        assert_eq!(
            input(serde_json::json!({"project_id": null})).project_id,
            None
        );
        let project = Uuid::new_v4();
        assert_eq!(
            input(serde_json::json!({"project_id": project})).project_id,
            Some(project)
        );
    }

    fn event(message_id: Option<Uuid>, user_message_id: Option<Uuid>) -> ChatStream {
        ChatStream {
            id: None,
            content: None,
            message_id,
            user_message_id,
            title: None,
            is_new: None,
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            cache_creation_tokens: None,
            latency_ms: None,
            cost: None,
            event: None,
            tool_call: None,
            tool_result: None,
            tool_status: None,
        }
    }

    #[test]
    fn message_start_names_the_reply_and_the_message_it_answers() {
        let reply = Uuid::new_v4();
        let sent = Uuid::new_v4();
        assert_eq!(
            event(Some(reply), Some(sent)).to_string(),
            format!(r#"{{"message_id":"{reply}","user_message_id":"{sent}"}}"#)
        );
    }

    #[test]
    fn other_events_leave_user_message_id_out() {
        let reply = Uuid::new_v4();
        assert_eq!(
            event(Some(reply), None).to_string(),
            format!(r#"{{"message_id":"{reply}"}}"#)
        );
    }
}
