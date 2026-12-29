// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::dto::admin_ai::GrenginFundingSource;
use crate::services::grengin_engine::GrenginEngine;
use crate::{
    auth::{claims::Claims, error::Error},
    dto::models::ModelType,
    dto::prompt::Prompt,
    dto::skills::SkillToolsConfig,
    dto::{
        chat_stream::{
            ActiveSkillInfo, ArtifactSavedPayload, BudgetWarningPayload, ChatInput, ChatStream,
            ChatStreamEvent, ChatStreamEvents, ChatStreamPayload, ChatStreamToolCall,
            ChatStreamToolResult, ChatStreamToolStatus, ChatStreamWebSearchAction, ChatToolKind,
            ElicitationDecision, ElicitationResponseRequest, McpApprovalRequired,
            McpElicitationRequired, McpReconnectRequiredEvent, McpToolProgress, ResumeStreamQuery,
            SkillsActivePayload, ToolCallState, ToolDecision, ToolDecisionRequest,
        },
        files::File,
    },
    error::{AppError, ChatStreamError, ErrorResponse},
    models::{
        conversations,
        mcp_access_policies::McpPermission,
        mcp_executions,
        messages::{self, ChatRole, StopReason},
        users,
    },
    services::provider_stream::{
        StreamParseResult, StreamParser, StreamWebSearchAction as ParsedWebSearchAction,
        StreamWebSearchState, ToolCall, ToolInput, parse_web_search_action,
        update_web_search_action_state, update_web_search_results_state,
    },
    services::{
        artifacts::{
            ARTIFACT_SYSTEM_HINT, ArtifactAccum, ArtifactParseEvent, ArtifactParser,
            content_type_to_ext,
        },
        builtin_tools::{
            BuiltinRun, ReplyRuns, add_builtin_tools, builtin_prompt_tokens, code_run_summary,
            drop_skills_that_break_web_search, execute as execute_builtin, mark_code_call,
        },
        chat_attachments::{
            history_attachment_budget, hydrate_prompt_files, validate_incoming_attachments,
        },
        chat_helpers::{
            effective_max_tokens, effective_native_web_search, supports_native_web_search,
            validate_turn_messages,
        },
        chat_history::{load_history, load_recent_prompts},
        chat_stream_helpers::{
            ContentCheckpoint, DepartmentBudgetGate, ToolRoundOutcome, access_refused_event_data,
            deliver_reply, department_budget_status, ensure_budget_pricing,
            ensure_model_whitelisted, model_identifiers, next_tool_round,
            persistence_error_event_data, record_stop_reason, refresh_spender_budget,
            response_stopped_event_data, stop_reason_for_provider_error, with_stop_reason,
        },
        chat_usage::{TurnEnd, TurnUsage, UsageTotals, with_usage_estimated},
        connector_tokens::{
            UserToken, needs_reconnect, reconnect_failure, sign_in_rejected, unavailable_failure,
            user_token as connector_user_token,
        },
        connector_tool_summary::{
            ToolFailure, connector_call_summary, fixed_summary, result_summary, result_view,
            stored_tool_call, stored_tool_result, tool_details,
        },
        conversation_access::{
            can_access_conversation, find_active_conversation_for_user, link_project,
            load_readable_linked_projects, readable_project,
        },
        department_policies::check_model_allowed,
        file_storage::{FileWrite, StorageCategory, safe_file_name, store_file_bytes},
        mcp_client::McpClientError,
        mcp_helpers::{
            McpOauthErrorPayload, McpOauthPrompt, McpOauthRequiredEvent, build_mcp_oauth_prompt,
            build_mcp_server_context, resolve_mcp_tool_descriptor,
        },
        mcp_tools::{gateway_tool_output, load_mcp_tools, request_local_tool_names},
        message_branches::{ThreadEntry, add_to_thread, is_shown, last_shown_message},
        message_helpers::{EditInProgress, EditStatus, PendingEdit, begin_pending_edit},
        provider_chat::{
            LlmStreamError, LlmStreamEvent, PluginStreamParser, build_plugin_chat_request,
            estimate_request_tokens, plugin_event_stream, provider_error_class,
        },
        provider_resolver::{ResolveProviderError, model_route, resolve_provider},
        rag::{
            EmbeddingTarget, ProjectContext, add_project_context, assemble_prompts_with_budget,
            begin_history_snapshot, build_retrieval_prompt, embed_messages, embed_retrieval_query,
            end_history_snapshot, has_searchable_project_sources, load_project_context,
            load_summary, project_instructions_text, summary_usable_with_cutoff,
            update_conversation_summary,
        },
        reply_feed::{ReplyFeed, record, resumable_reply, resume_position},
        reply_ledger::{charge_unsaved_reply, save_reply},
        skills_helpers::{load_skill_knowledge_for_stream, load_skills_for_stream},
        system_prompts,
    },
    services::{
        image_gen_helpers::{
            ImageTokenRates, ImageTurn, charge_failed_image, generate_and_save,
            requested_image_count,
        },
        llm_usage_gate::ensure_user_llm_still_allowed,
        model_pricing::ModelPricing,
        models_cache::get_model_info_cached,
    },
    state::{PromptDelivery, SharedState},
    utils::cost_calc::{to_chat_web_search_result, tool_input_to_value},
    utils::llm_error::extract_llm_error_message,
};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{
        Sse,
        sse::{Event, KeepAlive},
    },
};
use chrono::Utc;
use futures_util::StreamExt;
use reqwest::StatusCode;
use rust_decimal::prelude::ToPrimitive;
use sea_orm::{
    ActiveModelTrait,
    ActiveValue::{NotSet, Set},
    EntityTrait, IntoActiveModel,
    prelude::Decimal,
};
use serde_json::{Value, json};
use std::{collections::HashMap, convert::Infallible};
use tokio::time::Instant;
use uuid::Uuid;

const TOOL_PROMPT_WAIT: std::time::Duration = std::time::Duration::from_secs(90);

#[utoipa::path(
    post,
    path = "/chat/stream/{chat_id}",
    summary = "Send a message in an existing chat and stream the reply",
    tag = "chat",
    params(
        ("chat_id" = Option<Uuid>, Path, description = "Optional Chat id to stream messages for exiting chat"),
    ),
    request_body = ChatInput,
    responses(
    (status = 200, content_type = "text/event-stream", body = ChatStream,
      examples(
    ("conversation" = (
      description = "event:conversation — emitted once at the start. is_new=true when a new conversation was created.",
      value = json!({
        "event": "conversation",
        "data": { "id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "title": "My first chat", "is_new": true }
      })
    )),
    ("budget_warning" = (
      description = "event:budget_warning — emitted after conversation when the department budget is low. Stream continues.",
      value = json!({
        "event": "budget_warning",
        "data": { "department_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "budget_available": "1.25", "action": "warn", "message": "Department budget is running low." }
      })
    )),
    ("skills" = (
      description = "event:skills — emitted when one or more skills are active (builtin skills are always auto-included). Emitted before message_start.",
      value = json!({
        "event": "skills",
        "data": { "skills": [{ "id": "00000000-0000-0000-0000-000000000001", "identifier": "artifact-create", "name": "Artifact Creator" }] }
      })
    )),
    ("image_generated" = (
      description = "event:image_generated — emitted for image generation models instead of the LLM event sequence (message_start/delta/message_end). Contains the saved file and cost. Followed by stream_finished and done. Not sent for an edit that a newer edit of the same message overtook: response_stopped (stop_reason user_edited) is sent instead and the image is not added to the conversation.",
      value = json!({
        "event": "image_generated",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "file_id": "92deac9e-7f9f-4d4f-a69b-43737cc2b3a7", "content_type": "image/png", "cost": 0.04 }
      })
    )),
    ("message_start" = (
      description = "event:message_start — emitted when the assistant message record is created. message_id is the reply (pass it to POST /chat/stream/{message_id}/cancel); user_message_id is the message you just sent, the id to use with PATCH /chat/{chat_id}/message/{message_id}/stream.",
      value = json!({
        "event": "message_start",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "user_message_id": "5d0f3c1e-8a2b-4b6e-9f3a-1c2d3e4f5a60" }
      })
    )),
    ("delta" = (
      description = "event:delta — one or more text chunks streamed from the model.",
      value = json!({
        "event": "delta",
        "data": { "text": "Hello world" }
      })
    )),
    ("event" = (
      description = "event:event — internal model event such as a thinking_delta from extended reasoning.",
      value = json!({
        "event": "event",
        "data": { "event": { "event_type": "thinking_delta", "text": "Considering options..." } }
      })
    )),
    ("tool_call" = (
      description = "event:tool_call — emitted when the model invokes a tool (web search, MCP tool, artifact, etc.).",
      value = json!({
        "event": "tool_call",
        "data": { "tool_call": { "tool_name": "web_search_call", "tool_id": "ws_123", "kind": "web_search", "web_search": { "query": "latest rust release" } } }
      })
    )),
    ("tool_result" = (
      description = "event:tool_result — emitted after a tool call completes with its output.",
      value = json!({
        "event": "tool_result",
        "data": { "tool_result": { "tool_name": "web_search_call", "tool_id": "ws_123", "kind": "web_search", "status": "success", "web_search": { "query": "latest rust release", "results": [{ "title": "Rust 1.80 released", "url": "https://blog.rust-lang.org" }] } } }
      })
    )),
    ("artifact_start" = (
      description = "event:artifact_start — emitted when an artifact opening tag is parsed. Signals start of streamed artifact content.",
      value = json!({
        "event": "artifact_start",
        "data": { "id": "art_abc123", "title": "Hello World Page", "contentType": "text/html" }
      })
    )),
    ("artifact_delta" = (
      description = "event:artifact_delta — streamed content chunk for an in-progress artifact.",
      value = json!({
        "event": "artifact_delta",
        "data": { "id": "art_abc123", "chunk": "<!DOCTYPE html>\n<html>" }
      })
    )),
    ("artifact_end" = (
      description = "event:artifact_end — emitted when the artifact closing tag is parsed. Artifact is now complete.",
      value = json!({
        "event": "artifact_end",
        "data": { "id": "art_abc123" }
      })
    )),
    ("artifact_saved" = (
      description = "event:artifact_saved — emitted after the stream ends once the artifact has been persisted to disk and the database. Contains the saved artifact and file IDs. streamId links back to the artifact_start/delta/end events.",
      value = json!({
        "event": "artifact_saved",
        "data": { "streamId": "art_abc123", "id": "e6096689-e23b-488a-b6f3-340d32edc723", "fileId": "75127ab4-08ea-4570-9132-0f78ef24083a", "title": "Hello World Page", "contentType": "text/html" }
      })
    )),
    ("message_end" = (
      description = "event:message_end — emitted when the model finishes. Contains token usage and cost.",
      value = json!({
        "event": "message_end",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "input_tokens": 320, "output_tokens": 85, "latency_ms": 1240, "cost": 0.00042 }
      })
    )),
    ("cancelled" = (
      description = "event:cancelled — the reply was stopped before it finished, either by POST /chat/stream/{message_id}/cancel or because the user edited a message in this conversation or switched to another version while it was generating. A switch that lands before the reply starts streaming stops it right after message_start, with no delta. Followed by response_stopped with the reason.",
      value = json!({
        "event": "cancelled",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6" }
      })
    )),
    ("response_stopped" = (
      description = "event:response_stopped — the assistant reply stopped before it finished; sent before stream_finished (when present) and done. stop_reason is user_cancelled (Stop pressed), user_edited (the user edited a message, sent a newer message in this conversation (including from another tab or API client), or switched to another version while it was generating, including before it started streaming, or a newer edit of the same message took over; the reply stays with the version it was sent in), provider_error (the model provider returned an error), network_error (the provider connection failed or dropped), or server_error (the reply could not be saved). The same value is returned as stop_reason on the message by GET /chat/{chat_id}. A reply whose client disconnects (for example a page refresh) keeps generating and is saved complete; GET /chat/{chat_id} returns it.",
      value = json!({
        "event": "response_stopped",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "stop_reason": "user_cancelled" }
      })
    )),
    ("done" = (
      description = "event:done — final event. Always emitted last (even after ai_error or cancelled).",
      value = json!({
        "event": "done",
        "data": {}
      })
    )),
    ("ai_error_quota" = (
      description = "event:ai_error (code 4005) — provider rate limit or API quota exhausted. Read detail.code to distinguish error types. Stream ends after this event.",
      value = json!({
        "event": "ai_error",
        "data": { "detail": { "type": "rich", "code": 4005, "description": "The openai API quota or rate limit has been exhausted.", "solution": "Check your API key quota and billing, or wait for the rate limit window to reset.", "description_key": "error.llm.api_quota_exhausted.description", "solution_key": "error.llm.api_quota_exhausted.solution", "params": { "app": "grengin", "provider": "openai" }, "external_code": null } }
      })
    )),
    ("ai_error_provider" = (
      description = "event:ai_error (code 4006) — provider returned an error inside the stream (discontinued model, bad request, server error). Stream ends after this event.",
      value = json!({
        "event": "ai_error",
        "data": { "detail": { "type": "rich", "code": 4006, "description": "Error from mistral: The model `mistral-small-latest` has been deprecated.", "solution": "Verify the selected model is available and your API key is valid.", "description_key": "error.llm.stream_provider_error.description", "solution_key": "error.llm.stream_provider_error.solution", "params": { "app": "grengin", "provider": "mistral", "message": "The model `mistral-small-latest` has been deprecated." }, "external_code": null } }
      })
    )),
    ("ai_error_connection" = (
      description = "event:ai_error (code 4007) — failed to initiate or reconnect a stream request. Stream ends after this event.",
      value = json!({
        "event": "ai_error",
        "data": { "detail": { "type": "rich", "code": 4007, "description": "Failed to establish or maintain a stream connection to gemini.", "solution": "Try again. If the problem persists, check the provider's status page.", "description_key": "error.llm.stream_connection_failed.description", "solution_key": "error.llm.stream_connection_failed.solution", "params": { "app": "grengin", "provider": "gemini" }, "external_code": null } }
      })
    ))
   )
   ),
    (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
    (status = 400, content_type = "application/json", body = ErrorResponse, description = "Validation error — empty messages (code=2002)"),
    (status = 403, content_type = "application/json", body = ErrorResponse, description = "LLM provider disabled by admin (code=4003), model not whitelisted by admin or not allowed for department (code=6002), or budget exceeded (code=6001)"),
    (status = 404, content_type = "application/json", body = ErrorResponse, description = "Conversation not found (code=5003)"),
    (status = 503, content_type = "application/json", body = ErrorResponse, description = "DB unavailable (code=5000) or timeout (code=5001)"),

    ),
)]
pub async fn handle_chat_stream_path_doc() {}

#[utoipa::path(
    post,
    path = "/chat/stream",
    summary = "Start a new chat and stream the reply",
    tag = "chat",
    request_body = ChatInput,
    responses(
    (status = 200, content_type = "text/event-stream", body = ChatStream,
      examples(
    ("conversation" = (
      description = "event:conversation — emitted once at the start. is_new=true when a new conversation was created.",
      value = json!({
        "event": "conversation",
        "data": { "id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "title": "My first chat", "is_new": true }
      })
    )),
    ("budget_warning" = (
      description = "event:budget_warning — emitted after conversation when the department budget is low. Stream continues.",
      value = json!({
        "event": "budget_warning",
        "data": { "department_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "budget_available": "1.25", "action": "warn", "message": "Department budget is running low." }
      })
    )),
    ("skills" = (
      description = "event:skills — emitted when one or more skills are active (builtin skills are always auto-included). Emitted before message_start.",
      value = json!({
        "event": "skills",
        "data": { "skills": [{ "id": "00000000-0000-0000-0000-000000000001", "identifier": "artifact-create", "name": "Artifact Creator" }] }
      })
    )),
    ("image_generated" = (
      description = "event:image_generated — emitted for image generation models instead of the LLM event sequence (message_start/delta/message_end). Contains the saved file and cost. Followed by stream_finished and done. Not sent for an edit that a newer edit of the same message overtook: response_stopped (stop_reason user_edited) is sent instead and the image is not added to the conversation.",
      value = json!({
        "event": "image_generated",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "file_id": "92deac9e-7f9f-4d4f-a69b-43737cc2b3a7", "content_type": "image/png", "cost": 0.04 }
      })
    )),
    ("message_start" = (
      description = "event:message_start — emitted when the assistant message record is created. message_id is the reply (pass it to POST /chat/stream/{message_id}/cancel); user_message_id is the message you just sent, the id to use with PATCH /chat/{chat_id}/message/{message_id}/stream.",
      value = json!({
        "event": "message_start",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "user_message_id": "5d0f3c1e-8a2b-4b6e-9f3a-1c2d3e4f5a60" }
      })
    )),
    ("delta" = (
      description = "event:delta — one or more text chunks streamed from the model.",
      value = json!({
        "event": "delta",
        "data": { "text": "Hello world" }
      })
    )),
    ("event" = (
      description = "event:event — internal model event such as a thinking_delta from extended reasoning.",
      value = json!({
        "event": "event",
        "data": { "event": { "event_type": "thinking_delta", "text": "Considering options..." } }
      })
    )),
    ("tool_call" = (
      description = "event:tool_call — emitted when the model invokes a tool (web search, MCP tool, artifact, etc.).",
      value = json!({
        "event": "tool_call",
        "data": { "tool_call": { "tool_name": "web_search_call", "tool_id": "ws_123", "kind": "web_search", "web_search": { "query": "latest rust release" } } }
      })
    )),
    ("tool_result" = (
      description = "event:tool_result — emitted after a tool call completes with its output.",
      value = json!({
        "event": "tool_result",
        "data": { "tool_result": { "tool_name": "web_search_call", "tool_id": "ws_123", "kind": "web_search", "status": "success", "web_search": { "query": "latest rust release", "results": [{ "title": "Rust 1.80 released", "url": "https://blog.rust-lang.org" }] } } }
      })
    )),
    ("artifact_start" = (
      description = "event:artifact_start — emitted when an artifact opening tag is parsed. Signals start of streamed artifact content.",
      value = json!({
        "event": "artifact_start",
        "data": { "id": "art_abc123", "title": "Hello World Page", "contentType": "text/html" }
      })
    )),
    ("artifact_delta" = (
      description = "event:artifact_delta — streamed content chunk for an in-progress artifact.",
      value = json!({
        "event": "artifact_delta",
        "data": { "id": "art_abc123", "chunk": "<!DOCTYPE html>\n<html>" }
      })
    )),
    ("artifact_end" = (
      description = "event:artifact_end — emitted when the artifact closing tag is parsed. Artifact is now complete.",
      value = json!({
        "event": "artifact_end",
        "data": { "id": "art_abc123" }
      })
    )),
    ("artifact_saved" = (
      description = "event:artifact_saved — emitted after the stream ends once the artifact has been persisted to disk and the database. Contains the saved artifact and file IDs. streamId links back to the artifact_start/delta/end events.",
      value = json!({
        "event": "artifact_saved",
        "data": { "streamId": "art_abc123", "id": "e6096689-e23b-488a-b6f3-340d32edc723", "fileId": "75127ab4-08ea-4570-9132-0f78ef24083a", "title": "Hello World Page", "contentType": "text/html" }
      })
    )),
    ("message_end" = (
      description = "event:message_end — emitted when the model finishes. Contains token usage and cost.",
      value = json!({
        "event": "message_end",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "input_tokens": 320, "output_tokens": 85, "latency_ms": 1240, "cost": 0.00042 }
      })
    )),
    ("cancelled" = (
      description = "event:cancelled — the reply was stopped before it finished, either by POST /chat/stream/{message_id}/cancel or because the user edited a message in this conversation or switched to another version while it was generating. A switch that lands before the reply starts streaming stops it right after message_start, with no delta. Followed by response_stopped with the reason.",
      value = json!({
        "event": "cancelled",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6" }
      })
    )),
    ("response_stopped" = (
      description = "event:response_stopped — the assistant reply stopped before it finished; sent before stream_finished (when present) and done. stop_reason is user_cancelled (Stop pressed), user_edited (the user edited a message, sent a newer message in this conversation (including from another tab or API client), or switched to another version while it was generating, including before it started streaming, or a newer edit of the same message took over; the reply stays with the version it was sent in), provider_error (the model provider returned an error), network_error (the provider connection failed or dropped), or server_error (the reply could not be saved). The same value is returned as stop_reason on the message by GET /chat/{chat_id}. A reply whose client disconnects (for example a page refresh) keeps generating and is saved complete; GET /chat/{chat_id} returns it.",
      value = json!({
        "event": "response_stopped",
        "data": { "message_id": "3fa85f64-5717-4562-b3fc-2c963f66afa6", "stop_reason": "user_cancelled" }
      })
    )),
    ("done" = (
      description = "event:done — final event. Always emitted last (even after ai_error or cancelled).",
      value = json!({
        "event": "done",
        "data": {}
      })
    )),
    ("ai_error_quota" = (
      description = "event:ai_error (code 4005) — provider rate limit or API quota exhausted. Read detail.code to distinguish error types. Stream ends after this event.",
      value = json!({
        "event": "ai_error",
        "data": { "detail": { "type": "rich", "code": 4005, "description": "The openai API quota or rate limit has been exhausted.", "solution": "Check your API key quota and billing, or wait for the rate limit window to reset.", "description_key": "error.llm.api_quota_exhausted.description", "solution_key": "error.llm.api_quota_exhausted.solution", "params": { "app": "grengin", "provider": "openai" }, "external_code": null } }
      })
    )),
    ("ai_error_provider" = (
      description = "event:ai_error (code 4006) — provider returned an error inside the stream (discontinued model, bad request, server error). Stream ends after this event.",
      value = json!({
        "event": "ai_error",
        "data": { "detail": { "type": "rich", "code": 4006, "description": "Error from mistral: The model `mistral-small-latest` has been deprecated.", "solution": "Verify the selected model is available and your API key is valid.", "description_key": "error.llm.stream_provider_error.description", "solution_key": "error.llm.stream_provider_error.solution", "params": { "app": "grengin", "provider": "mistral", "message": "The model `mistral-small-latest` has been deprecated." }, "external_code": null } }
      })
    )),
    ("ai_error_connection" = (
      description = "event:ai_error (code 4007) — failed to initiate or reconnect a stream request. Stream ends after this event.",
      value = json!({
        "event": "ai_error",
        "data": { "detail": { "type": "rich", "code": 4007, "description": "Failed to establish or maintain a stream connection to gemini.", "solution": "Try again. If the problem persists, check the provider's status page.", "description_key": "error.llm.stream_connection_failed.description", "solution_key": "error.llm.stream_connection_failed.solution", "params": { "app": "grengin", "provider": "gemini" }, "external_code": null } }
      })
    ))
   )
   ),
    (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
    (status = 400, content_type = "application/json", body = ErrorResponse, description = "Validation error — empty messages (code=2002)"),
    (status = 403, content_type = "application/json", body = ErrorResponse, description = "LLM provider disabled by admin (code=4003), model not whitelisted by admin or not allowed for department (code=6002), or budget exceeded (code=6001)"),
    (status = 404, content_type = "application/json", body = ErrorResponse, description = "Conversation not found (code=5003)"),
    (status = 503, content_type = "application/json", body = ErrorResponse, description = "DB unavailable (code=5000) or timeout (code=5001)"),
    ),
)]
pub async fn handle_chat_stream_doc() {}

#[utoipa::path(
    post,
    path = "/chat/stream/{message_id}/cancel",
    tag = "chat",
    description = "Stops an assistant reply that is still generating (the Stop button). Pass the message_id from the reply's message_start event; this works for replies from POST /chat/stream, POST /chat/stream/{chat_id} and PATCH /chat/{chat_id}/message/{message_id}/stream.\n\nIf the client still has the stream open, it ends with cancelled, response_stopped (stop_reason user_cancelled), stream_finished and done. The text generated so far is kept, and GET /chat/{chat_id} returns the message with stop_reason user_cancelled. Stopping an edit's reply keeps the edit with the partial reply.\n\nClosing the stream does not stop a reply: it keeps generating and is saved, so Stop works whether or not the client still has the stream open. A reply that was already stopped for another reason (for example user_edited) keeps that reason.\n\nOnly a reply generating on the server instance that receives this request can be stopped.",
    params(
        ("message_id" = Uuid, Path, description = "Assistant message id from the reply's message_start event")
    ),
    responses(
        (status = 202, description = "The reply was generating and has been stopped; it is stored with stop_reason user_cancelled unless it had already stopped for another reason"),
        (status = 204, description = "Nothing to stop: the reply already finished, failed, or is generating on another server instance; the message is left unchanged"),
        (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
        (status = 404, content_type = "application/json", body = ErrorResponse, description = "Message not found, or it belongs to another user's conversation (code=1001)"),
        (status = 503, content_type = "application/json", body = ErrorResponse, description = "DB unavailable (code=5000) or timeout (code=5001)"),
    )
)]
pub async fn cancel_chat_stream(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(message_id): Path<Uuid>,
) -> Result<StatusCode, AppError> {
    let message = messages::Entity::find_by_id(message_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("cancel stream message lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    let conversation = conversations::Entity::find_by_id(message.conversation_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("cancel stream conversation lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    if !can_access_conversation(conversation.user_id, claims.user_id) {
        return Err(AppError::ResourceNotFound);
    }

    if app_state.cancel_stream(message_id).await {
        Ok(StatusCode::ACCEPTED)
    } else {
        Ok(StatusCode::NO_CONTENT)
    }
}

// Delivers the user's decision on a write step that is waiting for approval. Like cancel, it only
// reaches a reply generating on this instance. 202 when delivered, 204 when there is nothing waiting.
// Intentionally not in the OpenAPI document yet, to keep this change off shared doc files.
pub async fn decide_tool_approval(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(message_id): Path<Uuid>,
    Json(request): Json<ToolDecisionRequest>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let message = messages::Entity::find_by_id(message_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("tool decision message lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    let conversation = conversations::Entity::find_by_id(message.conversation_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("tool decision conversation lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    if !can_access_conversation(conversation.user_id, claims.user_id) {
        return Err(AppError::ResourceNotFound);
    }

    if app_state
        .record_tool_decision(
            message_id,
            request.prompt_id,
            &request.tool_id,
            request.decision,
        )
        .await
    {
        Ok((StatusCode::ACCEPTED, Json(json!({"accepted":true}))))
    } else {
        Ok((StatusCode::CONFLICT, Json(json!({"accepted":false}))))
    }
}

// Delivers the user's answer to a waiting elicitation prompt. Like cancel and tool-decision, it only
// reaches a reply generating on this instance. 202 when delivered, 409 when the prompt is no longer waiting.
// Intentionally not in the OpenAPI document yet, to keep this change off shared doc files.
pub async fn respond_tool_elicitation(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(message_id): Path<Uuid>,
    Json(request): Json<ElicitationResponseRequest>,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let message = messages::Entity::find_by_id(message_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("elicitation message lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    let conversation = conversations::Entity::find_by_id(message.conversation_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("elicitation conversation lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    if !can_access_conversation(conversation.user_id, claims.user_id) {
        return Err(AppError::ResourceNotFound);
    }

    let answer = match request.decision {
        ElicitationDecision::Accept => crate::services::mcp_elicitation::ElicitationAnswer::Accept(
            request.content.unwrap_or_else(|| serde_json::json!({})),
        ),
        ElicitationDecision::Decline => {
            crate::services::mcp_elicitation::ElicitationAnswer::Decline
        }
        ElicitationDecision::Cancel => crate::services::mcp_elicitation::ElicitationAnswer::Cancel,
    };

    Ok(
        match app_state
            .record_elicitation(message_id, request.prompt_id, &request.tool_id, answer)
            .await
        {
            PromptDelivery::Delivered => (StatusCode::ACCEPTED, Json(json!({"accepted":true}))),
            PromptDelivery::Closed => (StatusCode::CONFLICT, Json(json!({"accepted":false}))),
            PromptDelivery::InvalidAnswer => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"accepted":false, "error":"invalid_mcp_prompt_answer"})),
            ),
        },
    )
}

fn tool_prompt_resolved(prompt_id: Uuid, decision: impl serde::Serialize) -> Event {
    Event::default()
        .event("mcp_prompt_resolved")
        .data(json!({ "prompt_id": prompt_id, "decision": decision }).to_string())
}

fn elicitation_form_validator(
    params: &rmcp::model::ElicitRequestParams,
) -> Result<Option<jsonschema::Validator>, ()> {
    let rmcp::model::ElicitRequestParams::FormElicitationParams {
        requested_schema, ..
    } = params
    else {
        return Ok(None);
    };
    // rmcp parses a restricted, primitive-only schema. Use the local dialect;
    // do not resolve schema dialects by fetching a connector-provided URI.
    let mut schema = serde_json::to_value(requested_schema).map_err(|_| ())?;
    let object = schema.as_object_mut().ok_or(())?;
    object.remove("$schema");
    object.insert("additionalProperties".into(), json!(false));
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .should_validate_formats(true)
        .build(&schema)
        .map(Some)
        .map_err(|_| ())
}

// Builds the client-facing event for one elicitation prompt from the MCP request.
fn elicitation_required_event(
    tool_id: String,
    prompt_id: Uuid,
    tool: &crate::services::mcp_tools::McpToolDescriptor,
    params: &rmcp::model::ElicitRequestParams,
) -> McpElicitationRequired {
    match params {
        rmcp::model::ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => McpElicitationRequired {
            tool_id,
            prompt_id,
            server_id: tool.server_id,
            server_name: tool.server_name.clone(),
            mode: "form".to_string(),
            message: message.clone(),
            requested_schema: serde_json::to_value(requested_schema).ok(),
            url: None,
        },
        rmcp::model::ElicitRequestParams::UrlElicitationParams { message, url, .. } => {
            McpElicitationRequired {
                tool_id,
                prompt_id,
                server_id: tool.server_id,
                server_name: tool.server_name.clone(),
                mode: "url".to_string(),
                message: message.clone(),
                requested_schema: None,
                url: Some(url.clone()),
            }
        }
        // Forward-compatible: a future elicitation mode we don't model yet is surfaced as a plain
        // prompt so the user can still decline or cancel it.
        _ => McpElicitationRequired {
            tool_id,
            prompt_id,
            server_id: tool.server_id,
            server_name: tool.server_name.clone(),
            mode: "form".to_string(),
            message: "This step needs your input.".to_string(),
            requested_schema: None,
            url: None,
        },
    }
}

#[utoipa::path(
    get,
    path = "/chat/stream/{message_id}/events",
    tag = "chat",
    description = "Reconnects to an assistant reply that is still generating, for a page that lost its stream (for example after a refresh). Pass the message_id of a reply that GET /chat/{chat_id} shows with `generating: true`.\n\nThe response is the reply's own server-sent events from the start of its stream (conversation, message_start, deltas, tool and artifact events, stream_finished, done), each with an `id` that is its 1-based position, then the new ones live until the reply ends. To continue after a dropped connection, send the last id received as the Last-Event-ID header or as `after`; only later events are sent. The request needs the bearer token, so open it with fetch rather than the browser's EventSource. If the stream ends without a `done` event, reconnect from the last id. Edit replies can be followed the same way.\n\n404 means there is nothing to reconnect to: the reply has finished, never streamed, grew too large to keep, or is generating on another instance after a restart. Then read GET /chat/{chat_id} and poll it while `generating` is true.",
    params(
        ("message_id" = Uuid, Path, description = "Assistant message id of the generating reply"),
        ResumeStreamQuery,
        ("Last-Event-ID" = Option<String>, Header, description = "The id of the last event received; takes precedence over `after`")
    ),
    responses(
        (status = 200, content_type = "text/event-stream", description = "The reply's events from the requested position, then live until it ends"),
        (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
        (status = 404, content_type = "application/json", body = ErrorResponse, description = "Nothing to reconnect to, or the message belongs to another user's conversation (code=1001); read the conversation instead"),
        (status = 503, content_type = "application/json", body = ErrorResponse, description = "DB unavailable (code=5000) or timeout (code=5001)"),
    )
)]
pub async fn resume_chat_stream(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(message_id): Path<Uuid>,
    Query(query): Query<ResumeStreamQuery>,
    headers: HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, AppError> {
    let feed = resumable_reply(&app_state, claims.user_id, message_id).await?;
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok());
    let position = resume_position(last_event_id, query.after);
    Ok(Sse::new(feed.try_follow(position)?).keep_alive(KeepAlive::new()))
}

pub async fn handle_chat_stream(
    claims: Claims,
    mut chat_id: Option<Path<Uuid>>,
    State(app_state): State<SharedState>,
    pending_edit: Option<Extension<PendingEdit>>,
    Json(mut req): Json<ChatInput>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>>, AppError> {
    validate_turn_messages(&req)?;
    let start = Instant::now();
    let (provider, model_name, gateway_installation) =
        model_route(&app_state, &req.provider, &req.model_name).await?;
    let via_gateway = gateway_installation.is_some() && GrenginEngine::is_key(&provider);
    let selected_tools = req.selected_tools.clone().unwrap_or_default();
    let request_selected_mcp_servers = req.selected_mcp_servers.clone().unwrap_or_default();
    let selected_mcp_servers = request_selected_mcp_servers.clone();
    let transient_skill_ids = req.selected_skills.clone().unwrap_or_default();
    let web_search = req.web_search;
    let provider_key = provider.to_lowercase();
    let provider_config = resolve_provider(&app_state, &provider_key)
        .await
        .map_err(|error| match error {
            ResolveProviderError::NotConfigured => AppError::LlmProviderNotConfigured {
                provider: provider.clone(),
            },
            ResolveProviderError::Disabled => AppError::LlmProviderDisabledByAdmin {
                provider: provider.clone(),
            },
            ResolveProviderError::Unknown => AppError::InvalidLlmProvider {
                provider: provider.clone(),
            },
        })?;
    if provider_config.chat().is_none() && provider_config.images().is_none() {
        return Err(AppError::LlmProviderNotConfigured {
            provider: provider.clone(),
        });
    }
    let mut budget_warning: Option<BudgetWarningPayload> = None;
    let mut budget_configured = false;
    let user = users::Entity::find_by_id(claims.user_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("find user error: {e}");
            AppError::DbTimeout
        })?;
    let user_department = user.as_ref().and_then(|user| user.department_id);
    if let Some(user) = user {
        let allowed = check_model_allowed(
            &app_state.database,
            user.department_id,
            &provider,
            &model_name,
        )
        .await
        .map_err(|e| {
            eprintln!("department model check error: {e}");
            AppError::DbTimeout
        })?;
        if !allowed {
            return Err(AppError::DepartmentModelNotAllowed {
                provider: provider.clone(),
                model: model_name.clone(),
            });
        }

        if let Some(department_id) = user.department_id {
            let (budget_gate, budget_available, configured) =
                department_budget_status(&app_state.database, department_id, Decimal::ZERO).await?;
            budget_configured = configured;
            match budget_gate {
                DepartmentBudgetGate::Open => {}
                DepartmentBudgetGate::Block => {
                    return Err(AppError::DepartmentBudgetExceeded);
                }
                DepartmentBudgetGate::Warn => {
                    budget_warning = Some(BudgetWarningPayload {
                        department_id,
                        budget_available: budget_available.to_string(),
                        action: "warn",
                        message:
                            "Department budget is exhausted for the current period. The chat will proceed, but usage may exceed the budget."
                                .to_string(),
                    });
                }
            }
        }
    }

    let plugin_model = match crate::services::provider_models::find_provider_model(
        provider_config.as_ref(),
        &provider_key,
        &app_state.live_models_cache,
        &model_name,
    )
    .await
    {
        Ok(Some(model)) => Some(model),
        Ok(None) => None,
        Err(error) => {
            eprintln!(
                "provider plugin model lookup failed: {}",
                provider_error_class(&error)
            );
            None
        }
    };
    if via_gateway
        && plugin_model
            .as_ref()
            .is_none_or(|model| model.id.as_str() != model_name)
    {
        return Err(AppError::ValidationInvalidField {
            field: "model_name",
        });
    }
    let plugin_is_image_only =
        provider_config.images().is_some() && provider_config.chat().is_none();
    let plugin_model_supports_web_search = plugin_model
        .as_ref()
        .and_then(crate::services::provider_models::native_web_search_support);
    let plugin_model_info = plugin_model
        .map(|model| crate::services::provider_models::to_model_info(&provider_key, model));
    let catalog_model =
        match get_model_info_cached(&app_state.req_client, &provider_key, &model_name).await {
            Ok(model) => model,
            Err(error) => {
                eprintln!("models cache error: {error}");
                None
            }
        };
    let catalog_model_supports_web_search = catalog_model
        .as_ref()
        .map(|model| model.supports_web_search);
    let (max_output_tokens, is_image_gen) =
        match catalog_model.as_ref().or(plugin_model_info.as_ref()) {
            Some(model) => (
                model.max_output_tokens,
                model.model_type == ModelType::ImageGenerator,
            ),
            None => (None, plugin_is_image_only),
        };
    let image_count = if is_image_gen {
        requested_image_count(
            req.image_count,
            catalog_model.as_ref(),
            plugin_model_info.as_ref(),
        )?
    } else {
        1
    };
    let pricing = ModelPricing::of(catalog_model.as_ref().or(plugin_model_info.as_ref()));
    let image_rates = ImageTokenRates::of(catalog_model.as_ref(), plugin_model_info.as_ref());
    ensure_model_whitelisted(
        &app_state,
        &provider,
        &provider_key,
        &model_name,
        &model_identifiers(
            &model_name,
            &provider_key,
            plugin_model_info.as_ref(),
            catalog_model.as_ref(),
        ),
    )
    .await?;
    ensure_budget_pricing(
        budget_configured,
        catalog_model.as_ref().or(plugin_model_info.as_ref()),
        image_rates.per_image.filter(|_| is_image_gen),
    )?;
    if !is_image_gen && provider_config.chat().is_none() {
        return Err(AppError::LlmProviderNotConfigured {
            provider: provider.clone(),
        });
    }
    let model_supports_web_search = supports_native_web_search(
        plugin_model_supports_web_search,
        catalog_model_supports_web_search,
    );
    let supports_mcp_tools = provider_config
        .descriptor()
        .capabilities
        .chat
        .as_ref()
        .is_some_and(|chat| chat.tools);
    // Built-in tools join every chat, so a model its plugin lists as without tools must not get them.
    let supports_builtin_tools = supports_mcp_tools
        && plugin_model_info
            .as_ref()
            .is_none_or(|model| model.supports_tools);
    let max_tokens = effective_max_tokens(
        req.max_tokens,
        max_output_tokens.and_then(|value| u32::try_from(value).ok()),
    );
    validate_incoming_attachments(&app_state, claims.user_id, &mut req.messages, is_image_gen)
        .await?;
    if let Some(conversation_id) = req.conversation_id {
        chat_id = Some(Path(conversation_id));
    }
    let requested_project = match req.project_id {
        Some(project_id) => {
            Some(readable_project(&app_state.database, project_id, claims.user_id).await?)
        }
        None => None,
    };
    let mut metadata = json!({
       "webSearch":req.web_search,
       "selectedTools":selected_tools.clone()
    });
    if gateway_installation.is_some() {
        metadata["requestedModel"] = json!(&req.model_name);
        metadata["fundingSource"] = json!(if via_gateway {
            GrenginFundingSource::Grengin
        } else {
            GrenginFundingSource::OwnKey
        });
    }
    let last_message = req.messages.last();
    let retrieval_query = last_message.map(|m| m.content.clone()).unwrap_or_default();
    let input_image_file_ids: Vec<Uuid> = req
        .messages
        .iter()
        .rev()
        .find(|m| !m.files.is_empty())
        .map(|m| m.files.iter().map(|f| f.id).collect())
        .unwrap_or_default();
    let image_prompt = retrieval_query.clone();
    let mut summary_prompt: Option<Prompt> = None;
    let mut retrieval_prompt: Option<Prompt> = None;
    let mut project_context: Option<ProjectContext> = None;
    let mut recent_prompts: Vec<Prompt> = Vec::new();
    let mut linked_projects = Vec::new();
    let mut edit_in_progress: Option<EditInProgress> = None;
    let mut thread_parent: Option<Uuid> = None;
    let (conversation_id, title) = if let Some(Path(conversation_id)) = chat_id {
        let conversation =
            find_active_conversation_for_user(&app_state.database, conversation_id, claims.user_id)
                .await?;
        edit_in_progress =
            begin_pending_edit(conversation_id, pending_edit.map(|Extension(edit)| edit));
        if edit_in_progress.is_none() {
            let claim = crate::services::message_branches::claim_plain_turn(
                &app_state.database,
                conversation_id,
            )
            .await?;
            app_state
                .interrupt_older_streams(conversation_id, claim)
                .await;
        }
        let history_cutoff = edit_in_progress
            .as_ref()
            .map(EditInProgress::history_cutoff);
        let mut conversation_active = conversation.clone().into_active_model();
        conversation_active.updated_at = Set(Utc::now());
        conversation_active
            .update(&app_state.database)
            .await
            .map_err(|e| {
                eprintln!("Db update one error {:?}", e);
                AppError::DbTimeout
            })?;
        if let Some(project) = &requested_project {
            link_project(&app_state.database, conversation_id, project.id).await?;
        }
        linked_projects =
            load_readable_linked_projects(&app_state.database, conversation_id, claims.user_id)
                .await?;

        // Project sources need only an embedding model; RAG_ENABLED is conversation memory.
        let mut retrieval_embedding = None;
        let rag = &app_state.settings.rag;
        let search_projects = has_searchable_project_sources(&app_state, &linked_projects).await;
        if (rag.enabled && rag.retrieval_enabled) || search_projects {
            retrieval_embedding = embed_retrieval_query(
                &app_state,
                claims.user_id,
                conversation_id,
                &retrieval_query,
            )
            .await?;
        }
        project_context = load_project_context(
            &app_state,
            &linked_projects,
            retrieval_embedding.as_ref().filter(|_| search_projects),
            rag.retrieval_top_k,
            !via_gateway,
        )
        .await;

        let history_attachment_bytes = history_attachment_budget(&req.messages, is_image_gen);
        let snapshot = begin_history_snapshot(&app_state.database).await?;
        // A new message continues the thread on screen; an edit's new version takes the edited
        // message's parent instead, so the two become versions of each other.
        thread_parent = match edit_in_progress.as_ref() {
            Some(edit) => edit.parent_id(),
            None => last_shown_message(&snapshot, conversation_id).await?,
        };
        if app_state.settings.rag.enabled {
            let recent = load_recent_prompts(
                &snapshot,
                conversation_id,
                app_state.settings.rag.recent_message_pairs,
                history_cutoff,
                history_attachment_bytes,
            )
            .await?;
            let recent_boundary = recent.boundary;
            recent_prompts = recent.prompts;
            if app_state.settings.rag.summary_enabled {
                if let Some(summary) = load_summary(&snapshot, conversation_id).await? {
                    if !summary.summary.trim().is_empty()
                        && summary_usable_with_cutoff(summary.last_message_at, history_cutoff)
                    {
                        summary_prompt = Some(Prompt {
                            role: ChatRole::System,
                            text: format!("Conversation summary:\n{}", summary.summary),
                            files: Vec::new(),
                        });
                    }
                }
            }
            if app_state.settings.rag.retrieval_enabled
                && let Some(query) = retrieval_embedding.as_ref()
                && let Some(text) = build_retrieval_prompt(
                    &app_state,
                    &snapshot,
                    conversation_id,
                    query,
                    recent_boundary.or(history_cutoff),
                )
                .await?
            {
                retrieval_prompt = Some(Prompt {
                    role: ChatRole::System,
                    text,
                    files: Vec::new(),
                });
            }
        } else {
            recent_prompts = load_history(
                &snapshot,
                conversation_id,
                history_cutoff,
                history_attachment_bytes,
            )
            .await?;
        }
        end_history_snapshot(snapshot).await?;
        (conversation_id, None)
    } else {
        let first_message = req
            .messages
            .first()
            .ok_or(AppError::ValidationEmptyField { field: "messages" })?;
        let created = crate::services::conversation_titles::create_conversation(
            &app_state,
            provider_config.as_ref(),
            crate::dto::conversation_titles::NewConversation {
                user_id: claims.user_id,
                department_id: user_department,
                provider: provider.clone(),
                model: model_name.clone(),
                prompt: first_message.content.clone(),
                files: first_message.files.clone(),
                metadata: metadata.clone(),
                is_image_gen,
                via_gateway,
                pricing: pricing.clone(),
            },
        )
        .await?;
        if let Some(project) = requested_project {
            link_project(&app_state.database, created.0, project.id).await?;
            let project = std::slice::from_ref(&project);
            let query = if has_searchable_project_sources(&app_state, project).await {
                embed_retrieval_query(&app_state, claims.user_id, created.0, &retrieval_query)
                    .await?
            } else {
                None
            };
            project_context = load_project_context(
                &app_state,
                project,
                query.as_ref(),
                app_state.settings.rag.retrieval_top_k,
                !via_gateway,
            )
            .await;
            linked_projects = project.to_vec();
        }
        created
    };
    let mut previous_message_id = thread_parent;
    // Sent back on message_start, so a client can edit the message it just sent.
    let mut user_message_id: Option<Uuid> = None;
    let mut embedding_targets: Vec<EmbeddingTarget> = Vec::new();
    for message in &req.messages {
        let new_message_id = Uuid::new_v4();
        let mut created_at = Utc::now();
        metadata["files"] = message
            .files
            .iter()
            .map(|f| serde_json::to_value(f).unwrap())
            .collect::<Vec<serde_json::Value>>()
            .into();
        let mut new_message = messages::ActiveModel {
            id: Set(new_message_id),
            conversation_id: Set(conversation_id),
            previous_message_id: Set(previous_message_id),
            role: Set(message.role),
            deleted: Set(edit_in_progress.is_some()),
            inactive_branch: Set(false),
            message_content: Set(message.content.clone()),
            model_provider: Set(provider.clone()),
            model_name: Set(model_name.clone()),
            request_id: Set(None),
            request_tokens: Set(0),
            response_tokens: Set(0),
            tools_calls: Set(Vec::new()),
            tools_results: Set(Vec::new()),
            created_at: Set(created_at),
            updated_at: Set(created_at),
            total_tokens: Set(0),
            latency: Set(start.elapsed().as_millis() as i32),
            cost: Set(Decimal::from(0)),
            metadata: Set(Some(metadata.clone())),
        };
        if edit_in_progress.is_some() {
            new_message.insert(&app_state.database).await.map_err(|e| {
                eprintln!("Db one insert error {:?}", e);
                AppError::DbTimeout
            })?;
        } else {
            created_at = add_to_thread(
                &app_state.database,
                &mut new_message,
                conversation_id,
                previous_message_id,
                ThreadEntry::Sent,
            )
            .await?;
        }
        previous_message_id = Some(new_message_id);
        if message.role == ChatRole::User {
            user_message_id = Some(new_message_id);
        }
        if let Some(edit) = edit_in_progress.as_mut() {
            edit.record_attempt_message(new_message_id);
        }
        if matches!(message.role, ChatRole::User | ChatRole::Assistant) {
            embedding_targets.push(EmbeddingTarget {
                message_id: new_message_id,
                conversation_id,
                role: message.role,
                content: message.content.clone(),
                created_at,
            });
        }
    }

    let current_prompts: Vec<Prompt> = req
        .messages
        .into_iter()
        .map(|message| Prompt {
            text: message.content,
            role: message.role,
            files: message.files,
        })
        .collect();
    let system_prompt_text =
        match system_prompts::resolve_system_prompt(&app_state.database, claims.user_id).await {
            Ok(Some(prompt)) if !prompt.prompt_text.trim().is_empty() => Some(prompt.prompt_text),
            _ => None,
        };
    let project_instructions = project_instructions_text(&linked_projects, via_gateway);
    let context_budget = app_state.settings.rag.max_context_tokens;
    let mut previous_prompts = if app_state.settings.rag.enabled {
        assemble_prompts_with_budget(
            summary_prompt,
            retrieval_prompt,
            recent_prompts,
            current_prompts.clone(),
            context_budget,
        )
    } else {
        recent_prompts
            .into_iter()
            .chain(current_prompts.iter().cloned())
            .collect()
    };
    if let Some(text) = system_prompt_text {
        previous_prompts.insert(
            0,
            Prompt {
                role: ChatRole::System,
                text,
                files: Vec::new(),
            },
        );
    }
    if let Some(project_text) = project_instructions {
        if let Some(existing) = previous_prompts
            .iter_mut()
            .find(|p| p.role == ChatRole::System)
        {
            existing.text = format!("{}\n\n---\n\n{}", project_text, existing.text);
        } else {
            previous_prompts.insert(
                0,
                Prompt {
                    role: ChatRole::System,
                    text: project_text,
                    files: Vec::new(),
                },
            );
        }
    }
    let mut active_skills = if is_image_gen {
        vec![]
    } else {
        load_skills_for_stream(
            &app_state.database,
            conversation_id,
            claims.user_id,
            &transient_skill_ids,
            supports_builtin_tools,
        )
        .await
    };
    drop_skills_that_break_web_search(
        &mut active_skills,
        provider_config.descriptor().id.as_str(),
        web_search,
        model_supports_web_search,
    );
    let mut skill_web_search = false;
    let mut skill_mcp_server_ids: Vec<Uuid> = Vec::new();
    if !active_skills.is_empty() {
        let skill_ids: Vec<uuid::Uuid> = active_skills.iter().map(|s| s.id).collect();
        let knowledge_map =
            load_skill_knowledge_for_stream(&app_state.database, &skill_ids, !via_gateway).await;
        let skill_role_blocks: Vec<String> = active_skills
            .iter()
            .filter_map(|s| {
                let instructions = s.instructions.as_deref().unwrap_or("").trim().to_string();
                let knowledge = knowledge_map.get(&s.id).cloned().unwrap_or_default();
                if instructions.is_empty() && knowledge.is_empty() {
                    return None;
                }
                let mut block = if via_gateway {
                    String::new()
                } else {
                    format!("## Skill: {}", s.name)
                };
                if !instructions.is_empty() {
                    block.push('\n');
                    block.push_str(&instructions);
                }
                if !knowledge.is_empty() {
                    block.push_str("\n\n### Knowledge\n");
                    block.push_str(&knowledge);
                }
                Some(block)
            })
            .collect();
        if !skill_role_blocks.is_empty() {
            let skill_text = skill_role_blocks.join("\n\n---\n\n");
            if let Some(sys) = previous_prompts
                .iter_mut()
                .find(|p| p.role == ChatRole::System)
            {
                sys.text = format!("{}\n\n---\n\n{}", sys.text, skill_text);
            } else {
                previous_prompts.insert(
                    0,
                    Prompt {
                        role: ChatRole::System,
                        text: skill_text,
                        files: Vec::new(),
                    },
                );
            }
        }
        for skill in &active_skills {
            if let Some(config_json) = &skill.tools_config {
                let config = SkillToolsConfig::from_json(config_json);
                if config.web_search {
                    skill_web_search = true;
                }
                for id in config.mcp_server_ids {
                    if !skill_mcp_server_ids.contains(&id) {
                        skill_mcp_server_ids.push(id);
                    }
                }
            }
        }
    }
    let artifact_enabled = active_skills
        .iter()
        .any(|s| s.identifier == "artifact-create");
    let web_search =
        effective_native_web_search(web_search || skill_web_search, model_supports_web_search);
    let selected_mcp_servers = {
        let mut merged = selected_mcp_servers;
        for id in skill_mcp_server_ids {
            if !merged.contains(&id) {
                merged.push(id);
            }
        }
        merged
    };
    if artifact_enabled {
        if let Some(sys) = previous_prompts
            .iter_mut()
            .find(|p| p.role == ChatRole::System)
        {
            sys.text = format!("{}\n\n{}", sys.text, ARTIFACT_SYSTEM_HINT);
        } else {
            previous_prompts.insert(
                0,
                Prompt {
                    role: ChatRole::System,
                    text: ARTIFACT_SYSTEM_HINT.to_string(),
                    files: Vec::new(),
                },
            );
        }
    }
    let (mcp_tool_lookup, mcp_server_summaries) = if supports_mcp_tools {
        load_mcp_tools(
            &app_state,
            claims.user_id,
            &selected_mcp_servers,
            &selected_tools,
        )
        .await?
    } else {
        (HashMap::new(), Vec::new())
    };
    let mcp_tool_lookup = if via_gateway {
        request_local_tool_names(mcp_tool_lookup)
    } else {
        mcp_tool_lookup
    };
    if supports_mcp_tools
        && !via_gateway
        && let Some(context) = build_mcp_server_context(&mcp_server_summaries, &mcp_tool_lookup)
    {
        let insert_at = previous_prompts
            .iter()
            .position(|prompt| prompt.role != ChatRole::System)
            .unwrap_or(previous_prompts.len());
        previous_prompts.insert(
            insert_at,
            Prompt {
                role: ChatRole::System,
                text: context,
                files: Vec::new(),
            },
        );
    }
    add_project_context(
        &mut previous_prompts,
        project_context.as_ref(),
        context_budget + builtin_prompt_tokens(&active_skills),
    );
    let connector_tool_count = mcp_tool_lookup.len();
    let mut mcp_tool_lookup = mcp_tool_lookup;
    if supports_builtin_tools {
        add_builtin_tools(
            &mut mcp_tool_lookup,
            active_skills.iter().map(|skill| skill.identifier.as_str()),
        );
    }
    if !is_image_gen {
        hydrate_prompt_files(&mut previous_prompts, claims.user_id, &app_state).await?;
    }
    let provider_request = if !is_image_gen {
        let mut provider_request = build_plugin_chat_request(
            model_name.clone(),
            previous_prompts,
            req.temperature,
            max_tokens,
            &mcp_tool_lookup,
            web_search,
            req.config.clone().unwrap_or(Value::Null),
        );
        if !selected_tools.is_empty()
            && connector_tool_count == 1
            && let Some(tool_name) = mcp_tool_lookup
                .iter()
                .find(|(_, tool)| tool.builtin.is_none())
                .map(|(name, _)| name)
        {
            provider_request.tool_choice = Some(llm_plugin::ToolChoice::Named(tool_name.clone()));
        }
        Some(provider_request)
    } else {
        None
    };
    let stream_parser: Option<Box<dyn StreamParser>> = if !is_image_gen {
        Some(Box::new(PluginStreamParser::new()))
    } else {
        None
    };

    let feed = ReplyFeed::new_for_user(claims.user_id);
    let recorded_feed = feed.clone();
    let sse_stream = async_stream::try_stream! {
       let check_access = async |pending: Decimal| {
           if let Some(installation) = gateway_installation {
               let route = model_route(&app_state, GrenginEngine::KEY, &req.model_name).await?;
               if route.2 != Some(installation) || route.0 != provider || route.1 != model_name {
                   return Err(AppError::LlmProviderDisabledByAdmin { provider: GrenginEngine::KEY.into() });
               }
           }
           ensure_user_llm_still_allowed(&app_state, claims.user_id, &provider, &model_name, pending).await
       };
       if let Err(refusal) = check_access(Decimal::ZERO).await {
           yield Event::default().event(ChatStreamEvents::AiError.to_string()).data(access_refused_event_data(&provider, &refusal));
           yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
           return;
       }
       let mut message_content = String::new();
       let mut artifact_parser = ArtifactParser::new();
       let mut artifact_accumulator: HashMap<String, ArtifactAccum> = HashMap::new();
       let mut usage = TurnUsage::new(
           provider_request.as_ref().map(estimate_request_tokens).unwrap_or_default(),
       );
       let cost_of = |round: &UsageTotals| pricing.cost(round);
       let mut image_gen_cost: Decimal = Decimal::ZERO;
       let mut request_id: Option<String> = None;
       let mut tool_calls: Vec<serde_json::Value> = Vec::new();
       let mut tool_results: Vec<serde_json::Value> = Vec::new();
       let mut seen_tool_call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
       let mut tool_input_buffers: HashMap<String, String> = HashMap::new();
       let mut tool_inputs: HashMap<String, Value> = HashMap::new();
       let mut web_search_state: HashMap<String, StreamWebSearchState> = HashMap::new();
       let mut oauth_prompt_urls: HashMap<Uuid, McpOauthPrompt> = HashMap::new();
       let mut reconnect_signalled: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
       let mut oauth_required_seen = false;
       let mut last_web_search_call_id: Option<String> = None;
       let mcp_tooling_enabled = supports_mcp_tools && !mcp_tool_lookup.is_empty();
       let mut next_tool_results: Option<Vec<llm_plugin::ToolResult>> = None;
       let mut tool_round: usize = 0;
       let max_tool_rounds: usize = 3;
       let mut tool_limit_reached = false;
       let mut reply_runs = ReplyRuns::default();
       let mut pending_mcp_tool_calls: Vec<ToolCall> = Vec::new();
       // Tools this chat approved with "Always allow in this chat" during this reply, keyed by
       // (server_id, tool original name), so a repeated write is not re-queried mid-stream.
       let mut chat_tool_grants: std::collections::HashSet<(Uuid, String)> =
           std::collections::HashSet::new();
       // tool_id → tool_name for every tool_call SSE emitted to the client (non-artifact).
       // Used to flush unresolved calls as failed results when the stream ends early.
       let mut emitted_tc: HashMap<String, String> = HashMap::new();
       let mut completed_tr: std::collections::HashSet<String> = std::collections::HashSet::new();
       let latency = start
         .elapsed()
         .as_millis() as i32;
        let first_chat_stream = ChatStream{
          id: Some(conversation_id.clone()),
          title:title.clone(),
          message_id:None, user_message_id: None,
          is_new:Some(title.is_some()),
          content:None,
          input_tokens:None,
          output_tokens:None,
          latency_ms:None,
          cost:None,
          event:None,
          tool_call:None,
          cached_input_tokens:None,

          cache_creation_tokens:None,

          tool_result:None, tool_status: None,
        };
        yield Event::default().event(ChatStreamEvents::Conversation.to_string()).data(first_chat_stream.to_string());
        let mut budget_warning = budget_warning;
        if let Some(payload) = budget_warning.take() {
           let data = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
           yield Event::default().event(ChatStreamEvents::DepartmentBudgetWarning.to_string()).data(data);
        }
        if !active_skills.is_empty() {
            let skills_payload = SkillsActivePayload {
                skills: active_skills.iter().map(|s| ActiveSkillInfo {
                    id: s.id,
                    identifier: s.identifier.clone(),
                    name: s.name.clone(),
                    avatar: s.avatar.clone(),
                }).collect(),
            };
            if let Ok(data) = serde_json::to_string(&skills_payload) {
                yield Event::default().event(ChatStreamEvents::Skills.to_string()).data(data);
            }
        }
        // Image generation — no LLM stream, just generate + save + emit one event
        if is_image_gen {
            let img_message_id = Uuid::new_v4();
            let now = Utc::now();
            match generate_and_save(&app_state, claims.user_id, edit_in_progress.as_ref(), provider_config.as_ref(), &provider, &model_name, &image_prompt, &input_image_file_ids, image_count).await {
                Ok(ImageTurn::Superseded) => {
                    yield Event::default()
                        .event(ChatStreamEvents::ResponseStopped.to_string())
                        .data(response_stopped_event_data(img_message_id, StopReason::UserEdited));
                }
                Ok(ImageTurn::Generated(generated, image_tokens)) => {
                    let files_meta: Vec<serde_json::Value> = generated.iter().map(|image| {
                        let ext = if image.content_type == "image/png" { "png" } else { "webp" };
                        let file_id = image.file_id;
                        serde_json::to_value(File {
                            id: file_id,
                            name: format!("{file_id}.{ext}"),
                            content_type: image.content_type.clone(),
                            size: None,
                            openai_id: None,
                            base64: None,
                        }).unwrap_or_default()
                    }).collect();
                    image_gen_cost = image_tokens.cost(image_rates);
                    let total_input_tokens = image_tokens.total_input();
                    let total_output = image_tokens.total_output();
                    let mut img_msg = messages::ActiveModel {
                        id: Set(img_message_id),
                        conversation_id: Set(conversation_id.clone()),
                        previous_message_id: Set(previous_message_id),
                        deleted: Set(edit_in_progress.is_some()),
                        inactive_branch: Set(false),
                        role: Set(ChatRole::Assistant),
                        message_content: Set(String::new()),
                        model_provider: Set(provider.clone()),
                        model_name: Set(model_name.clone()),
                        request_tokens: Set(total_input_tokens),
                        response_tokens: Set(total_output),
                        total_tokens: Set(total_input_tokens.saturating_add(total_output)),
                        latency: Set(latency),
                        cost: Set(image_gen_cost),
                        request_id: Set(None),
                        tools_calls: Set(vec![]),
                        tools_results: Set(vec![]),
                        created_at: Set(now),
                        updated_at: Set(now),
                        metadata: Set(Some(json!({ "files": files_meta }))),
                    };
                    let inserted = if edit_in_progress.is_some() {
                        img_msg.clone().insert(&app_state.database).await.map(|_| ()).map_err(|e| {
                            eprintln!("image gen message insert error: {e}");
                            AppError::DbTimeout
                        })
                    } else {
                        add_to_thread(&app_state.database, &mut img_msg, conversation_id, previous_message_id, ThreadEntry::Reply).await.map(|_| ())
                    };
                    if let Err(e) = inserted {
                        eprintln!("image gen message insert error: {e:?}");
                        charge_unsaved_reply(&app_state.database, claims.user_id, &img_msg).await;
                        refresh_spender_budget(&app_state, claims.user_id).await;
                        yield Event::default()
                            .event(ChatStreamEvents::AiError.to_string())
                            .data(persistence_error_event_data());
                        yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                        return;
                    }
                    let mut superseded = false;
                    if let Some(mut edit) = edit_in_progress.take() {
                        edit.record_attempt_message(img_message_id);
                        let committed = match edit.claim(&app_state.database).await {
                            Ok(EditStatus::Current) => {
                                app_state.interrupt_older_streams(conversation_id, edit.request()).await;
                                edit.commit(&app_state.database).await
                            }
                            other => other,
                        };
                        match committed {
                            Ok(EditStatus::Current) => {}
                            // A newer edit took over, so this image stays hidden and is reported as stopped.
                            Ok(EditStatus::Superseded) => {
                                superseded = true;
                                record_stop_reason(&app_state.database, img_message_id, StopReason::UserEdited).await;
                            }
                            Err(error) => {
                                eprintln!("edit commit error: {error:?}");
                                refresh_spender_budget(&app_state, claims.user_id).await;
                                yield Event::default()
                                    .event(ChatStreamEvents::AiError.to_string())
                                    .data(persistence_error_event_data());
                                yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                                return;
                            }
                        }
                    }
                    if let Ok(Some(conversation)) = conversations::Entity::find_by_id(conversation_id.clone())
                        .one(&app_state.database)
                        .await
                    {
                        let new_total = conversation.total_cost + image_gen_cost;
                        let mut active_conv = conversation.into_active_model();
                        active_conv.total_cost = Set(new_total);
                        active_conv.updated_at = Set(now);
                        let _ = active_conv.update(&app_state.database).await;
                    }
                    refresh_spender_budget(&app_state, claims.user_id).await;
                    if superseded {
                        yield Event::default()
                            .event(ChatStreamEvents::ResponseStopped.to_string())
                            .data(response_stopped_event_data(img_message_id, StopReason::UserEdited));
                    } else {
                        for image in &generated {
                            if let Ok(data) = serde_json::to_string(&json!({
                                "message_id": img_message_id,
                                "file_id": image.file_id,
                                "content_type": image.content_type,
                                "cost": image_gen_cost.to_f32().unwrap_or(0.0),
                            })) {
                                yield Event::default()
                                    .event(ChatStreamEvents::ImageGenerated.to_string())
                                    .data(data);
                            }
                        }
                    }
                    let finished = ChatStream {
                        id: None,
                        title: None,
                        message_id: Some(img_message_id), user_message_id: None,
                        is_new: None,
                        content: None,
                        input_tokens: Some(total_input_tokens),
                        output_tokens: Some(total_output),
                        cached_input_tokens: None,
                        cache_creation_tokens: None,
                        latency_ms: Some(latency),
                        cost: image_gen_cost.to_f32(),
                        event: None,
                        tool_call: None,
                        tool_result: None, tool_status: None,
                    };
                    yield Event::default().event(ChatStreamEvents::StreamFinished.to_string()).data(finished.to_string());
                }
                Err(failure) => {
                    if let Some(tokens) = failure.billed {
                        charge_failed_image(&app_state, claims.user_id, &provider, &model_name, tokens, image_rates).await;
                        refresh_spender_budget(&app_state, claims.user_id).await;
                    }
                    let e = failure.error;
                    eprintln!("image gen error: {e:#}");
                    let err_str = e.to_string();
                    let stream_err = if err_str.contains(" 429 ") {
                        ChatStreamError::ApiQuotaExhausted { provider: provider.clone() }
                    } else {
                        let message = err_str
                            .split_once(": ")
                            .and_then(|(_, body)| extract_llm_error_message(body))
                            .unwrap_or(err_str);
                        ChatStreamError::ProviderError { provider: provider.clone(), message }
                    };
                    if let Ok(data) = serde_json::to_string(&stream_err.to_response()) {
                        yield Event::default()
                            .event(ChatStreamEvents::AiError.to_string())
                            .data(data);
                    }
                }
            }
            yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
            return;
        }

        let (Some(stream_parser), Some(provider_request), Some(chat)) =
            (stream_parser, provider_request, provider_config.chat())
        else {
            let stream_err = ChatStreamError::ProviderError {
                provider: provider.clone(),
                message: "provider does not support chat".to_string(),
            };
            let data = serde_json::to_string(&stream_err.to_response())
                .unwrap_or_else(|_| "{}".to_string());
            yield Event::default()
                .event(ChatStreamEvents::AiError.to_string())
                .data(data);
            yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
            return;
        };

        let new_message_id = Uuid::new_v4();
        let mut assistant_created_at = Utc::now();
        let mut new_llm_message = messages::ActiveModel {
           id: Set(new_message_id.clone()),
           conversation_id: Set(conversation_id.clone()),
           previous_message_id: Set(previous_message_id),
           deleted: Set(edit_in_progress.is_some()),
           inactive_branch: Set(false),
           role: Set(ChatRole::Assistant),
           message_content: Set(message_content.clone()),
           model_provider: Set(provider.clone()),
           model_name: Set(model_name.clone()),
           request_id: Set(request_id.clone()),
           request_tokens: Set(0),
           response_tokens: Set(0),
           tools_calls: Set(Vec::new()),
           tools_results: Set(Vec::new()),
           created_at: Set(assistant_created_at),
           updated_at: Set(assistant_created_at),
           total_tokens: Set(0),
           latency: Set(latency),
           cost: Set(Decimal::from(0)),
           metadata: Set(Some(json!({"webSearch":req.web_search}))),
         };
        // A plain reply is registered before its row exists, so a page reading the conversation never
        // sees it without generating. An edit's rows stay hidden until it commits, so it registers later.
        let early_cancel = if edit_in_progress.is_none() {
            Some(app_state.register_stream_cancel(new_message_id, conversation_id, None, feed.clone()).await)
        } else {
            None
        };
        let inserted = if edit_in_progress.is_some() {
            new_llm_message.clone().insert(&app_state.database).await.map(|_| ()).map_err(|e| {
                eprintln!("assistant message insert error: {e}");
                AppError::DbTimeout
            })
        } else {
            add_to_thread(&app_state.database, &mut new_llm_message, conversation_id, previous_message_id, ThreadEntry::Reply)
                .await
                .map(|stamped| assistant_created_at = stamped)
        };
        if let Err(error) = inserted {
            eprintln!("assistant message insert error: {error:?}");
            app_state.release_stream_cancel(new_message_id).await;
            yield Event::default()
                .event(ChatStreamEvents::AiError.to_string())
                .data(persistence_error_event_data());
            yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
            return;
        }
        // Only an edit commit or a branch switch decides where the reply sits and whether it is
        // shown, so the stream's later saves must not write these back over a switch.
        new_llm_message.previous_message_id = NotSet;
        new_llm_message.deleted = NotSet;
        new_llm_message.inactive_branch = NotSet;
        if let Some(edit) = edit_in_progress.as_mut() {
            edit.record_attempt_message(new_message_id);
            match edit.claim(&app_state.database).await {
                Ok(EditStatus::Current) => {}
                // A newer edit of this message already started replying, so this one stops here.
                Ok(EditStatus::Superseded) => {
                    record_stop_reason(&app_state.database, new_message_id, StopReason::UserEdited).await;
                    yield Event::default()
                        .event(ChatStreamEvents::ResponseStopped.to_string())
                        .data(response_stopped_event_data(new_message_id, StopReason::UserEdited));
                    yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                    return;
                }
                Err(error) => {
                    eprintln!("edit claim error: {error:?}");
                    yield Event::default()
                        .event(ChatStreamEvents::AiError.to_string())
                        .data(persistence_error_event_data());
                    yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                    return;
                }
            }
        }
        let cancel_handle = match early_cancel {
            Some(handle) => handle,
            None => {
                app_state
                    .register_stream_cancel(
                        new_message_id,
                        conversation_id,
                        edit_in_progress.as_ref().map(EditInProgress::view),
                        feed.clone(),
                    )
                    .await
            }
        };
        // A switch can only stop replies registered above; one that landed earlier has hidden
        // this reply with its version, so it stops the same way.
        if edit_in_progress.is_none()
            && matches!(is_shown(&app_state.database, new_message_id).await, Ok(false))
        {
            cancel_handle.cancel(StopReason::UserEdited);
        }
        let mut content_checkpoint = ContentCheckpoint::new(
            app_state.database.clone(),
            new_message_id,
            cancel_handle.clone(),
            app_state.stream_cancellations.clone(),
        );

        if let Some(edit) = &edit_in_progress {
            match edit.is_current(&app_state.database).await {
                Ok(true) => {},
                Ok(false) => {
                    cancel_handle.cancel(StopReason::UserEdited);
                    record_stop_reason(&app_state.database, new_message_id, StopReason::UserEdited).await;
                    content_checkpoint.finish();
                    yield Event::default().event(ChatStreamEvents::ResponseStopped.to_string()).data(response_stopped_event_data(new_message_id, StopReason::UserEdited));
                    yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                    return;
                },
                Err(_) => {
                    content_checkpoint.fail_with(StopReason::ServerError);
                    yield Event::default().event(ChatStreamEvents::AiError.to_string()).data(persistence_error_event_data());
                    yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                    return;
                }
            }
        }
        if cancel_handle.is_cancelled() {
            content_checkpoint.fail_with(cancel_handle.reason().unwrap_or(StopReason::UserCancelled));
            yield Event::default().event(ChatStreamEvents::ResponseStopped.to_string()).data(response_stopped_event_data(new_message_id, cancel_handle.reason().unwrap_or(StopReason::UserCancelled)));
            yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
            return;
        }

        // The provider request opens only once the reply row can record what it costs.
        let mut provider_session = match chat.start(provider_request).await {
            Ok(session) => session,
            Err(error) => {
                eprintln!("provider chat start failed: {}", provider_error_class(&error));
                content_checkpoint.fail_with(stop_reason_for_provider_error(&error));
                let stream_err = ChatStreamError::ProviderError {
                    provider: provider.clone(),
                    message: format!(
                        "provider plugin request failed ({})",
                        provider_error_class(&error)
                    ),
                };
                let data = serde_json::to_string(&stream_err.to_response())
                    .unwrap_or_else(|_| "{}".to_string());
                yield Event::default()
                    .event(ChatStreamEvents::AiError.to_string())
                    .data(data);
                yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                return;
            }
        };
        let mut event_source = match provider_session.stream().await {
            Ok(source) => plugin_event_stream(source),
            Err(error) => {
                eprintln!("provider stream start failed: {}", provider_error_class(&error));
                content_checkpoint.fail_with(stop_reason_for_provider_error(&error));
                let stream_err = if matches!(error.underlying(), llm_plugin::ProviderError::QuotaExhausted) {
                    ChatStreamError::ApiQuotaExhausted { provider: provider.clone() }
                } else {
                    ChatStreamError::ProviderError {
                        provider: provider.clone(),
                        message: format!(
                            "provider plugin request failed ({})",
                            provider_error_class(&error)
                        ),
                    }
                };
                let data = serde_json::to_string(&stream_err.to_response())
                    .unwrap_or_else(|_| "{}".to_string());
                yield Event::default()
                    .event(ChatStreamEvents::AiError.to_string())
                    .data(data);
                yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                return;
            }
        };

        // Emit before the event loop so message_start always arrives before any delta,
        // regardless of provider (Gemini fires usageMetadata only on the last chunk).
        yield Event::default()
            .event(ChatStreamEvents::MessageStart.to_string())
            .data(ChatStream {
                id: None, title: None, message_id: Some(new_message_id), user_message_id,
                is_new: None, content: None, input_tokens: None, output_tokens: None,
                cached_input_tokens: None, cache_creation_tokens: None,
                latency_ms: None, cost: None, event: None, tool_call: None, tool_result: None, tool_status: None,
            }.to_string());

       let mut persist_error: Option<sea_orm::DbErr> = None;
       let mut turn_failed = false;
       let mut stop_reason: Option<StopReason> = None;
       loop {
           let mut stream_should_continue = false;
           let mut stream_finished = false;
           'events: while let Some(event) = tokio::select! {
               biased;
               _ = cancel_handle.cancelled() => {
                   let totals = usage.ended_as(TurnEnd::Interrupted);
                   let cancel_cost = usage.charge(usage.cost_as(TurnEnd::Interrupted, cost_of));
                   let cancel_reason = cancel_handle.reason().unwrap_or(StopReason::UserCancelled);
                   stop_reason = Some(cancel_reason);
                   new_llm_message.updated_at = Set(Utc::now());
                   new_llm_message.request_tokens = Set(totals.input);
                   new_llm_message.response_tokens = Set(totals.output);
                   new_llm_message.total_tokens = Set(totals.total);
                   new_llm_message.cost = Set(cancel_cost);
                   new_llm_message.message_content = Set(message_content.clone());
                   new_llm_message.metadata = Set(Some(json!({
                       "webSearch": req.web_search,
                       "cancelled": true,
                       "stopReason": cancel_reason.as_str(),
                       "cachedInputTokens": totals.cached_input,
                       "cacheCreationTokens": totals.cache_creation,
                   })));
                   match save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                       Ok(_) => content_checkpoint.saved(Instant::now()),
                       Err(error) => persist_error = Some(error),
                   }

                   let cancel_event = ChatStream {
                       id: None,
                       title: None,
                       message_id: Some(new_message_id), user_message_id: None,
                       is_new: None,
                       content: None,
                       input_tokens: Some(totals.input),
                       output_tokens: Some(totals.output),
                       cached_input_tokens: None,
                       cache_creation_tokens: None,
                       latency_ms: Some(latency),
                       cost: cancel_cost.to_f32(),
                       event: None,
                       tool_call: None,
                       tool_result: None, tool_status: None,
                   };
                   yield Event::default()
                       .event(ChatStreamEvents::Cancelled.to_string())
                       .data(cancel_event.to_string());
                   stream_finished = true;
                   None
               }
               ev = event_source.next() => ev,
           } {
           match event {
               Ok(LlmStreamEvent::Open) => {}
               Ok(LlmStreamEvent::Message { event: _, data }) => {
                   let mut parse_results = vec![stream_parser.parse_event(&data)];
                   loop {
                       let pending = stream_parser.parse_event("");
                       if matches!(pending, StreamParseResult::None) {
                           break;
                       }
                       parse_results.push(pending);
                   }

                   for parse_result in parse_results {
                   match &parse_result {
                       StreamParseResult::TextDelta { text, request_id: rid } => {
                           message_content.push_str(text);
                           usage.streamed_output(text);
                           let totals = usage.reported_totals();
                           request_id = rid.clone();
                           new_llm_message.request_id = Set(request_id);
                           new_llm_message.updated_at = Set(Utc::now());
                           new_llm_message.message_content = Set(message_content.clone());
                           new_llm_message.request_tokens = Set(totals.input);
                           new_llm_message.response_tokens = Set(totals.output);
                           new_llm_message.total_tokens = Set(totals.total);
                           new_llm_message.cost = Set(usage.checkpoint_cost(cost_of));
                           let now = Instant::now();
                           if content_checkpoint.is_due(now) {
                               if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                                   persist_error = Some(error);
                                   break 'events;
                               }
                               content_checkpoint.saved(now);
                           } else {
                               content_checkpoint.defer(&message_content);
                           }
                           let (passthrough, parse_events) = artifact_parser.push(text);
                           if !passthrough.is_empty() {
                               let chat_stream = ChatStream {
                                   id: None, title: None, message_id: None, user_message_id: None, is_new: None,
                                   content: Some(passthrough),
                                   input_tokens: None, output_tokens: None,
                                   cached_input_tokens: None, cache_creation_tokens: None,
                                   latency_ms: None, cost: None,
                                   event: None, tool_call: None, tool_result: None, tool_status: None,
                               };
                               yield Event::default().event(ChatStreamEvents::Delta.to_string()).data(chat_stream.to_string());
                           }
                           for parse_event in parse_events {
                               match parse_event {
                                   ArtifactParseEvent::Start { id, title, content_type } => {
                                       artifact_accumulator.insert(id.clone(), ArtifactAccum {
                                           title: title.clone(),
                                           content_type: content_type.clone(),
                                           content: String::new(),
                                       });
                                       if let Ok(data) = serde_json::to_string(&serde_json::json!({
                                           "id": id, "title": title, "contentType": content_type,
                                       })) {
                                           yield Event::default().event(ChatStreamEvents::ArtifactStart.to_string()).data(data);
                                       }
                                   }
                                   ArtifactParseEvent::Delta { id, chunk } => {
                                       if let Some(acc) = artifact_accumulator.get_mut(&id) {
                                           acc.content.push_str(&chunk);
                                       }
                                       if let Ok(data) = serde_json::to_string(&serde_json::json!({
                                           "id": id, "chunk": chunk,
                                       })) {
                                           yield Event::default().event(ChatStreamEvents::ArtifactDelta.to_string()).data(data);
                                       }
                                   }
                                   ArtifactParseEvent::End { id } => {
                                       if let Ok(data) = serde_json::to_string(&serde_json::json!({ "id": id })) {
                                           yield Event::default().event(ChatStreamEvents::ArtifactEnd.to_string()).data(data);
                                       }
                                   }
                               }
                           }
                       }
                       StreamParseResult::TokenUsage{ request_id:req_id,input_tokens, output_tokens, total_tokens:t_tokens, cached_input_tokens, cache_creation_tokens} => {
                          usage.record(*input_tokens, *output_tokens, *t_tokens, *cached_input_tokens, *cache_creation_tokens);
                          let totals = usage.reported_totals();
                          request_id = req_id.clone();
                          new_llm_message.request_id = Set(request_id);
                          new_llm_message.updated_at = Set(Utc::now());
                          new_llm_message.request_tokens = Set(totals.input);
                          new_llm_message.response_tokens = Set(totals.output);
                          new_llm_message.total_tokens = Set(totals.total);
                          new_llm_message.cost = Set(usage.checkpoint_cost(cost_of));
                          new_llm_message.metadata = Set(Some(json!({
                              "webSearch": req.web_search,
                              "cachedInputTokens": totals.cached_input,
                              "cacheCreationTokens": totals.cache_creation,
                          })));
                          // Some providers report usage on every chunk; the end of the round saves the final count.
                          let now = Instant::now();
                          if content_checkpoint.is_due(now) {
                              if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                                  persist_error = Some(error);
                                  break 'events;
                              }
                              content_checkpoint.saved(now);
                          }
                       }
                       StreamParseResult::MessageStart { request_id:req_id,input_tokens,output_tokens,cached_input_tokens,cache_creation_tokens} => {
                          usage.record(*input_tokens, *output_tokens, None, *cached_input_tokens, *cache_creation_tokens);
                          let totals = usage.reported_totals();
                          request_id = Some(req_id.clone());
                          new_llm_message.request_id = Set(request_id);
                          new_llm_message.updated_at = Set(Utc::now());
                          new_llm_message.request_tokens = Set(totals.input);
                          new_llm_message.response_tokens = Set(totals.output);
                          new_llm_message.total_tokens = Set(totals.total);
                          new_llm_message.cost = Set(usage.checkpoint_cost(cost_of));
                          new_llm_message.metadata = Set(Some(json!({
                              "webSearch": req.web_search,
                              "cachedInputTokens": totals.cached_input,
                              "cacheCreationTokens": totals.cache_creation,
                          })));
                          if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                              persist_error = Some(error);
                              break 'events;
                          }
                       }
                       StreamParseResult::ToolInput(tool_input) => {
                           usage.streamed_output(&tool_input.partial_json);
                           let resolved_name = tool_input
                               .tool_name
                               .clone()
                               .unwrap_or_else(|| "tool_call".to_string());
                           // Only the provider's server tool is web search; every function call is a
                           // connector's, resolved or not, and its arguments stay server-side.
                           let is_web_search = tool_input.server_tool;
                           let descriptor = (!is_web_search && mcp_tooling_enabled)
                               .then(|| resolve_mcp_tool_descriptor(&mcp_tool_lookup, &resolved_name))
                               .flatten();
                           let mut parsed_input: Option<Value> = None;
                           if let Some(tool_id) = tool_input.tool_id.as_ref() {
                               let buffer = tool_input_buffers.entry(tool_id.clone()).or_default();
                               buffer.push_str(&tool_input.partial_json);
                               if let Ok(value) = serde_json::from_str::<Value>(buffer) {
                                   tool_inputs.insert(tool_id.clone(), value.clone());
                                   parsed_input = Some(value);
                               }
                           }
                           let tool_call = if is_web_search {
                               let web_search_action = tool_input
                                   .web_search
                                   .clone()
                                   .or_else(|| parsed_input.as_ref().and_then(parse_web_search_action));
                               let _ = update_web_search_action_state(
                                   &mut web_search_state,
                                   &mut last_web_search_call_id,
                                   tool_input.tool_id.clone(),
                                   web_search_action.clone(),
                               );
                               Some(ChatStreamToolCall {
                                   tool_name: resolved_name.clone(),
                                   tool_id: tool_input.tool_id.clone(),
                                   input_text: Some(tool_input.partial_json.clone()),
                                   input: None,
                                   kind: Some(ChatToolKind::WebSearch),
                                   web_search: web_search_action.map(|action| ChatStreamWebSearchAction {
                                       query: action.query,
                                       queries: action.queries,
                                   }),
                                   ..Default::default()
                               })
                           } else if let (Some(tool_id), Some(input_value)) =
                               (tool_input.tool_id.clone(), parsed_input.as_ref())
                           {
                               // A connector call is announced once, when its arguments are complete.
                               seen_tool_call_ids.insert(tool_id.clone()).then(|| {
                                   if descriptor.is_some() {
                                       pending_mcp_tool_calls.push(ToolCall {
                                           tool_name: resolved_name.clone(),
                                           tool_id: Some(tool_id.clone()),
                                           input: Some(ToolInput::Json(input_value.clone())),
                                           index: tool_input.index,
                                           raw: None,
                                           web_search: None,
                                       });
                                       emitted_tc.insert(tool_id.clone(), resolved_name.clone());
                                   }
                                   ChatStreamToolCall {
                                       summary: Some(connector_call_summary(descriptor, &resolved_name, Some(input_value))),
                                       tool_name: resolved_name.clone(),
                                       tool_id: Some(tool_id),
                                       kind: Some(ChatToolKind::Other),
                                       tool: descriptor.map(tool_details),
                                       state: Some(ToolCallState::Preparing),
                                       ..Default::default()
                                   }
                               })
                           } else {
                               None
                           };
                           if let Some(mut tool_call) = tool_call {
                               mark_code_call(&mut tool_call, descriptor, parsed_input.as_ref());
                               tool_call.text_offset = Some(message_content.encode_utf16().count());
                               tool_calls.push(stored_tool_call(&tool_call));
                               new_llm_message.tools_calls = Set(tool_calls.clone());
                               new_llm_message.updated_at = Set(Utc::now());
                               if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                                   persist_error = Some(error);
                                   break 'events;
                               }
                               let chat_stream = ChatStream {
                                   id:None,
                                   title:None,
                                   message_id:None, user_message_id: None,
                                   is_new:None,
                                   content:None,
                                   input_tokens:None,
                                   output_tokens:None,
                                   latency_ms:None,
                                   cost:None,
                                   event:None,
                                   tool_call:Some(tool_call),
                                   cached_input_tokens:None,

                                   cache_creation_tokens:None,

                                   tool_result:None, tool_status: None,
                               };
                               yield Event::default().event(ChatStreamEvents::ToolCall.to_string()).data(chat_stream.to_string());
                           }
                       }
                       StreamParseResult::EventLog { event_type, message, data } => {
                           // Reasoning is billed as output.
                           if event_type == "thinking_delta" {
                               usage.streamed_output(message.as_deref().unwrap_or_default());
                           }
                           let event = ChatStreamEvent {
                               event_type:event_type.clone(),
                               text: message.clone(),
                               data: data.as_ref().map(|value| ChatStreamPayload { value:value.clone() }),
                           };
                           let chat_stream = ChatStream {
                               id:None,
                               title:None,
                               message_id:None, user_message_id: None,
                               is_new:None,
                               content:None,
                               input_tokens:None,
                               output_tokens:None,
                               latency_ms:None,
                               cost:None,
                               event:Some(event),
                               tool_call:None,
                               cached_input_tokens:None,

                               cache_creation_tokens:None,

                               tool_result:None, tool_status: None,
                           };
                           yield Event::default().event(ChatStreamEvents::Event.to_string()).data(chat_stream.to_string());
                       }
                       StreamParseResult::ToolCall(call) => {
                           if let Some(id) = call.tool_id.as_ref() {
                               if !seen_tool_call_ids.insert(id.clone()) {
                                   continue;
                               }
                           }
                           let arguments = tool_input_to_value(call.input.as_ref());
                           if let Some(tool_id) = call.tool_id.as_ref() {
                               if !arguments.is_null() {
                                   tool_inputs.insert(tool_id.clone(), arguments.clone());
                               }
                           }
                           // Only function tools end in a call, so this is always a connector's, resolved or not.
                           let descriptor = mcp_tooling_enabled
                               .then(|| resolve_mcp_tool_descriptor(&mcp_tool_lookup, &call.tool_name))
                               .flatten();
                           if descriptor.is_some() {
                               pending_mcp_tool_calls.push(call.clone());
                               if let Some(id) = call.tool_id.as_ref() {
                                   emitted_tc.insert(id.clone(), call.tool_name.clone());
                               }
                           }
                           let mut tool_call = ChatStreamToolCall {
                               summary: Some(connector_call_summary(descriptor, &call.tool_name, Some(&arguments))),
                               tool_name: call.tool_name.clone(),
                               tool_id: call.tool_id.clone(),
                               kind: Some(ChatToolKind::Other),
                               tool: descriptor.map(tool_details),
                               state: Some(ToolCallState::Preparing),
                               text_offset: Some(message_content.encode_utf16().count()),
                               ..Default::default()
                           };
                           mark_code_call(&mut tool_call, descriptor, Some(&arguments));
                           tool_calls.push(stored_tool_call(&tool_call));
                           new_llm_message.tools_calls = Set(tool_calls.clone());
                           new_llm_message.updated_at = Set(Utc::now());
                           if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                               persist_error = Some(error);
                               break 'events;
                           }
                           let chat_stream = ChatStream {
                               id:None,
                               title:None,
                               message_id:None, user_message_id: None,
                               is_new:None,
                               content:None,
                               input_tokens:None,
                               output_tokens:None,
                               latency_ms:None,
                               cost:None,
                               event:None,
                               tool_call:Some(tool_call),
                               cached_input_tokens:None,

                               cache_creation_tokens:None,

                               tool_result:None, tool_status: None,
                           };
                           yield Event::default().event(ChatStreamEvents::ToolCall.to_string()).data(chat_stream.to_string());
                       }
                       StreamParseResult::WebSearchAction { tool_name: _, tool_id, query, queries } => {
                           let entry = update_web_search_action_state(
                               &mut web_search_state,
                               &mut last_web_search_call_id,
                               tool_id.clone(),
                               Some(ParsedWebSearchAction { query:query.clone(), queries:queries.clone() }),
                           );
                           if let Some((resolved_id, entry)) = entry {
                               if !seen_tool_call_ids.insert(resolved_id.clone()) {
                                   continue;
                               }
                               let tool_call = ChatStreamToolCall {
                                   tool_name: "web_search_call".to_string(),
                                   tool_id: Some(resolved_id),
                                   kind: Some(ChatToolKind::WebSearch),
                                   web_search: Some(ChatStreamWebSearchAction {
                                       query: entry.query.clone(),
                                       queries: entry.queries.clone(),
                                   }),
                                   text_offset: Some(message_content.encode_utf16().count()),
                                   ..Default::default()
                               };
                               tool_calls.push(stored_tool_call(&tool_call));
                               new_llm_message.tools_calls = Set(tool_calls.clone());
                               new_llm_message.updated_at = Set(Utc::now());
                               if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                                   persist_error = Some(error);
                                   break 'events;
                               }
                               let chat_stream = ChatStream {
                                   id:None,
                                   title:None,
                                   message_id:None, user_message_id: None,
                                   is_new:None,
                                   content:None,
                                   input_tokens:None,
                                   output_tokens:None,
                                   latency_ms:None,
                                   cost:None,
                                   event:None,
                                   tool_call:Some(tool_call),
                                   cached_input_tokens:None,

                                   cache_creation_tokens:None,

                                   tool_result:None, tool_status: None,
                               };
                               yield Event::default().event(ChatStreamEvents::ToolCall.to_string()).data(chat_stream.to_string());
                           }
                       }
                       StreamParseResult::WebSearchResult { tool_name: _, tool_id, results } => {
                           let entry = update_web_search_results_state(
                               &mut web_search_state,
                               &mut last_web_search_call_id,
                               tool_id.clone(),
                               results.clone(),
                           );
                           if let Some((resolved_id, entry)) = entry {
                               completed_tr.insert(resolved_id.clone());
                               let tool_result = ChatStreamToolResult {
                                   mcp: None,
                                   tool_name: Some("web_search_call".to_string()),
                                   tool_id: Some(resolved_id),
                                   kind: Some(ChatToolKind::WebSearch),
                                   status: Some("success".to_string()),
                                   web_search: Some(to_chat_web_search_result(&entry)),
                                   ..Default::default()
                               };
                               tool_results.push(serde_json::to_value(&tool_result).unwrap_or_else(|_| json!({})));
                               new_llm_message.tools_results = Set(tool_results.clone());
                               new_llm_message.updated_at = Set(Utc::now());
                               if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                                   persist_error = Some(error);
                                   break 'events;
                               }
                               let chat_stream = ChatStream {
                                   id:None,
                                   title:None,
                                   message_id:None, user_message_id: None,
                                   is_new:None,
                                   content:None,
                                   input_tokens:None,
                                   output_tokens:None,
                                   latency_ms:None,
                                   cost:None,
                                   event:None,
                                   tool_call:None,
                                   cached_input_tokens:None,

                                   cache_creation_tokens:None,

                                   tool_result:Some(tool_result), tool_status: None,
                               };
                               yield Event::default().event(ChatStreamEvents::ToolResult.to_string()).data(chat_stream.to_string());
                           }
                       }
                       StreamParseResult::Error { kind, message } => {
                         eprintln!("Stream error ({:?}): {}", kind, message);
                         let data = serde_json::to_string(
                             &ChatStreamError::from_stream_error(*kind, provider.clone(), message.clone()).to_response()
                         ).unwrap_or_else(|_| "{}".to_string());
                         yield Event::default().event(ChatStreamEvents::AiError.to_string()).data(data);
                         stop_reason = Some(StopReason::ProviderError);
                         turn_failed = true;
                         stream_finished = true;
                         break 'events;
                       }
                       StreamParseResult::None => {}
                   }
                   }
               }
               Err(e) => {
                   match e {
                     LlmStreamError::Ended => {
                       usage.round_ended();
                       let totals = usage.totals();
                       let message_cost = usage.charge(usage.cost_as(TurnEnd::Completed, cost_of));
                       new_llm_message.latency = Set(latency);
                       new_llm_message.request_tokens = Set(totals.input);
                       new_llm_message.response_tokens = Set(totals.output);
                       new_llm_message.total_tokens = Set(totals.total);
                       new_llm_message.cost = Set(message_cost);
                       new_llm_message.tools_calls = Set(tool_calls.clone());
                       new_llm_message.tools_results = Set(tool_results.clone());
                       new_llm_message.updated_at = Set(Utc::now());
                       if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                           persist_error = Some(error);
                           break 'events;
                       }
                       yield Event::default()
                           .event(ChatStreamEvents::MessageEnd.to_string())
                           .data(ChatStream {
                               id: None, title: None, message_id: Some(new_message_id), user_message_id: None,
                               is_new: None, content: None,
                               input_tokens: Some(totals.input),
                               output_tokens: Some(totals.output),
                               cached_input_tokens: (totals.cached_input > 0).then_some(totals.cached_input),
                               cache_creation_tokens: (totals.cache_creation > 0).then_some(totals.cache_creation),
                               latency_ms: Some(latency),
                               cost: message_cost.to_f32(),
                               event: None, tool_call: None, tool_result: None, tool_status: None,
                           }.to_string());
                       tool_limit_reached = mcp_tooling_enabled
                           && !pending_mcp_tool_calls.is_empty()
                           && tool_round >= max_tool_rounds;
                       if mcp_tooling_enabled
                           && !pending_mcp_tool_calls.is_empty()
                           && tool_round < max_tool_rounds
                       {
                           let mut provider_tool_results: Vec<llm_plugin::ToolResult> = Vec::new();

                           'mcp_calls: for call in pending_mcp_tool_calls.drain(..) {
                               if cancel_handle.is_cancelled() {
                                   break;
                               }
                               let Some(tool_ref) = resolve_mcp_tool_descriptor(&mcp_tool_lookup, &call.tool_name).cloned() else {
                                   continue;
                               };
                               let mut args_value = tool_input_to_value(call.input.as_ref());
                               if let Some(tool_id) = call.tool_id.as_ref() {
                                   let use_buffered = matches!(args_value, Value::Null)
                                       || matches!(args_value, Value::Object(ref map) if map.is_empty());
                                   if use_buffered {
                                       if let Some(buffered) = tool_inputs.get(tool_id) {
                                           args_value = buffered.clone();
                                       }
                                   }
                               }
                               let args_for_call = match args_value {
                                   Value::Object(_) => args_value.clone(),
                                   Value::Null => json!({}),
                                   other => json!({ "value": other }),
                               };

                               if let Some(builtin) = tool_ref.builtin {
                                   if let Some(tool_id) = call.tool_id.clone() {
                                       let chat_stream = ChatStream {
                                           tool_status: Some(ChatStreamToolStatus { tool_id, state: ToolCallState::Running }),
                                           ..Default::default()
                                       };
                                       yield Event::default().event(ChatStreamEvents::ToolStatus.to_string()).data(chat_stream.to_string());
                                   }
                                   let exec_start = Instant::now();
                                   let Some(run) = crate::services::mcp_execution::cancellable_tool_call(
                                       &cancel_handle,
                                       execute_builtin(&app_state, claims.user_id, builtin, &args_for_call, &mut reply_runs),
                                   ).await else {
                                       break;
                                   };
                                   let duration_ms = exec_start.elapsed().as_millis() as i32;
                                   if let Some(id) = call.tool_id.as_ref() {
                                       completed_tr.insert(id.clone());
                                   }
                                   let BuiltinRun { details, state, timeout_s, is_error, model_output } = run;
                                   let tool_result = ChatStreamToolResult {
                                       tool_name: Some(call.tool_name.clone()),
                                       tool_id: call.tool_id.clone(),
                                       kind: Some(ChatToolKind::Code),
                                       status: Some(if is_error { "error" } else { "success" }.to_string()),
                                       summary: Some(code_run_summary(&details)),
                                       state: Some(state),
                                       duration_ms: Some(duration_ms),
                                       timeout_s,
                                       code_run: Some(details),
                                       ..Default::default()
                                   };
                                   tool_results.push(stored_tool_result(&tool_result));
                                   new_llm_message.tools_results = Set(tool_results.clone());
                                   new_llm_message.updated_at = Set(Utc::now());
                                   if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                                       persist_error = Some(error);
                                       break 'events;
                                   }
                                   let chat_stream = ChatStream { tool_result: Some(tool_result), ..Default::default() };
                                   yield Event::default().event(ChatStreamEvents::ToolResult.to_string()).data(chat_stream.to_string());
                                   if let Some(call_id) = call.tool_id.clone() {
                                       provider_tool_results.push(llm_plugin::ToolResult {
                                           call_id: llm_plugin::ToolCallId::new(call_id),
                                           name: call.tool_name.clone(),
                                           output: crate::services::mcp_execution::output_for_model(model_output),
                                           is_error,
                                       });
                                   }
                                   continue;
                               }

                               let access_error = match tool_ref.permission {
                                   McpPermission::Denied => Some("mcp access denied".to_string()),
                                   McpPermission::ReadOnly if !tool_ref.is_read_only => {
                                       Some("mcp access read_only: tool is not read-only".to_string())
                                   }
                                   _ => None,
                               };

                               let mut oauth_prompt: Option<McpOauthPrompt> = None;
                               let mut oauth_prompt_event: Option<McpOauthPrompt> = None;
                               let mut reconnect_required = false;
                               let mut exec_start = Instant::now();
                               let mut grant_after_success = None;
                               let call_result = 'dispatch: {
                                   if let Some(error) = access_error {
                                       break 'dispatch Err(ToolFailure::new(error, ToolCallState::Blocked));
                                   }
                                   if !tool_ref.is_read_only && call.tool_id.is_none() {
                                       break 'dispatch Err(ToolFailure::new(
                                           "No tool call ID for approval", ToolCallState::Blocked,
                                       ));
                                   }
                                   let client = app_state.mcp_clients.read().await.get(&tool_ref.server_id).cloned();
                                   let requirement = client.as_ref().map(|client| client.connection_requirement());
                                   let requires_oauth = requirement.is_some_and(|requirement| requirement.signs_in_through_oauth());
                                   let user_token = if requirement.is_some_and(|requirement| requirement.needs_user_token()) {
                                       connector_user_token(&app_state, claims.user_id, tool_ref.server_id, client.as_ref().and_then(|value| value.http_url_for_transport().ok())).await
                                   } else {
                                       UserToken::Missing
                                   };
                                   let issued = user_token.issued().cloned();
                                   let auth_token = issued.as_ref().map(|issued| issued.secret.clone());
                                   match client {
                                       Some(_) if requires_oauth && user_token == UserToken::ReconnectRequired => {
                                           reconnect_required = true;
                                           Err(reconnect_failure())
                                       }
                                       Some(_) if requires_oauth && user_token == UserToken::Unavailable => {
                                           Err(unavailable_failure())
                                       }
                                       Some(client) => {
                                           if requires_oauth && auth_token.is_none() {
                                               let prompt = if let Some(existing) =
                                                   oauth_prompt_urls.get(&tool_ref.server_id)
                                               {
                                                   Some(existing.clone())
                                               } else {
                                                   match build_mcp_oauth_prompt(
                                                       &app_state,
                                                       tool_ref.server_id,
                                                       claims.user_id,
                                                   )
                                                   .await
                                                   {
                                                       Ok(prompt) => {
                                                           oauth_prompt_urls
                                                               .insert(tool_ref.server_id, prompt.clone());
                                                           oauth_prompt_event = Some(prompt.clone());
                                                           Some(prompt)
                                                       }
                                                       Err(err) => {
                                                           eprintln!("mcp oauth prompt error: {:?}", err);
                                                           None
                                                       }
                                                   }
                                               };
                                               if let Some(prompt) = prompt.clone() {
                                                   oauth_prompt = Some(prompt);
                                                   oauth_required_seen = true;
                                               }
                                               if let Some(prompt) = oauth_prompt_event.clone() {
                                                   let payload = McpOauthRequiredEvent {
                                                       text: format!(
                                                           "Connect {} account to continue.",
                                                           prompt.server_name
                                                       ),
                                                       server_id: tool_ref.server_id,
                                                       server_name: prompt.server_name.clone(),
                                                       authorization_url: prompt.authorization_url.clone(),
                                                       tool_name: tool_ref.original_name.clone(),
                                                       tool_call_id: call.tool_id.clone(),
                                                   };
                                                   let data = serde_json::to_string(&payload)
                                                       .unwrap_or_else(|_| "{}".to_string());
                                                   yield Event::default()
                                                       .event("mcp_oauth_required")
                                                       .data(data);
                                               }
                                               Err(ToolFailure::new("mcp oauth connection required", ToolCallState::NeedsInput))
                                           } else {
                                               if !tool_ref.is_read_only
                                                   && let Some(approval_tool_id) = call.tool_id.clone()
                                               {
                                                   let grant_key =
                                                       (tool_ref.server_id, tool_ref.original_name.clone());
                                                   let already_allowed = chat_tool_grants.contains(&grant_key)
                                                       || crate::services::mcp_access::chat_allows_tool(
                                                           &app_state.database,
                                                           conversation_id,
                                                           claims.user_id,
                                                           tool_ref.server_id,
                                                           &tool_ref.original_name,
                                                       )
                                                       .await;
                                                   if !already_allowed {
                                                       // Re-check access before asking, and again at dispatch
                                                       // in case it changes while the user is deciding.
                                                       if let Err(error) = crate::services::mcp_tools::ensure_current_access(
                                                           &app_state.database, &client, &tool_ref.original_name, claims.user_id,
                                                       ).await {
                                                           break 'dispatch Err(ToolFailure::from(error));
                                                       }
                                                       let Some(pending) = cancel_handle.begin_tool_decision(approval_tool_id.clone()) else {
                                                           break 'mcp_calls;
                                                       };
                                                       let prompt_id = pending.id();
                                                       let deadline = Instant::now() + TOOL_PROMPT_WAIT;
                                                       let status = ChatStream {
                                                           tool_status: Some(ChatStreamToolStatus {
                                                               tool_id: approval_tool_id.clone(),
                                                               state: ToolCallState::NeedsApproval,
                                                           }),
                                                           ..Default::default()
                                                       };
                                                       yield Event::default()
                                                           .event(ChatStreamEvents::ToolStatus.to_string())
                                                           .data(status.to_string());
                                                       let approval = McpApprovalRequired {
                                                           tool_id: approval_tool_id.clone(),
                                                           prompt_id,
                                                           server_id: tool_ref.server_id,
                                                           server_name: tool_ref.server_name.clone(),
                                                           action: tool_ref
                                                               .title
                                                               .clone()
                                                               .unwrap_or_else(|| tool_ref.original_name.clone()),
                                                           access: if tool_ref.destructive_hint == Some(true) {
                                                               "Deletes data".to_string()
                                                           } else {
                                                               "May change data".to_string()
                                                           },
                                                           arguments: args_for_call.clone(),
                                                       };
                                                       yield Event::default().event("mcp_approval_required").data(
                                                           serde_json::to_string(&approval)
                                                               .unwrap_or_else(|_| "{}".to_string()),
                                                       );
                                                       let decision = tokio::select! {
                                                           biased;
                                                           _ = cancel_handle.cancelled() => break 'mcp_calls,
                                                           decision = tokio::time::timeout_at(deadline, pending.answer()) => decision,
                                                       };
                                                       let decision = match decision {
                                                           Ok(Some(decision)) => decision,
                                                           Ok(None) => break 'mcp_calls,
                                                           Err(_) => break 'dispatch Err(ToolFailure::from(
                                                               McpClientError::Timeout(TOOL_PROMPT_WAIT),
                                                           )),
                                                       };
                                                       yield tool_prompt_resolved(prompt_id, decision);
                                                       match decision {
                                                           ToolDecision::Deny => break 'dispatch Err(ToolFailure::new(
                                                               "You declined this step. Do not retry it.",
                                                               ToolCallState::Declined,
                                                           )),
                                                           ToolDecision::AllowAlways => grant_after_success = Some(grant_key),
                                                           ToolDecision::AllowOnce => {}
                                                       }
                                                   }
                                               }
                                               exec_start = Instant::now();
                                               if let Some(tool_id) = call.tool_id.clone() {
                                                   let chat_stream = ChatStream {
                                                       tool_status: Some(ChatStreamToolStatus { tool_id, state: ToolCallState::Running }),
                                                       ..Default::default()
                                                   };
                                                   yield Event::default().event(ChatStreamEvents::ToolStatus.to_string()).data(chat_stream.to_string());
                                               }
                                               let (session_tx, mut session_rx) =
                                                   tokio::sync::mpsc::channel(4);
                                               let call_future = crate::services::mcp_execution::cancellable_tool_call(
                                                   &cancel_handle,
                                                   crate::services::mcp_tools::call_with_current_access(
                                                       &app_state.database,
                                                       &client,
                                                       &tool_ref.original_name,
                                                       args_for_call.clone(),
                                                       auth_token,
                                                       claims.user_id,
                                                       Some(session_tx),
                                                   ),
                                               );
                                               tokio::pin!(call_future);
                                               // The call keeps being polled while a question is open,
                                               // so its original deadline and Stop still apply.
                                               let call_outcome = 'active_call: loop {
                                                   tokio::select! {
                                                       biased;
                                                       outcome = &mut call_future => break outcome,
                                                       Some(message) = session_rx.recv() => {
                                                           match message {
                                                               crate::services::mcp_elicitation::SessionMessage::Elicitation(prompt) => {
                                                                   use crate::services::mcp_elicitation::ElicitationAnswer;
                                                                   let mut resolution = None;
                                                                   let answer = if let Some(tool_id) = call.tool_id.clone()
                                                                       && let Ok(validator) = elicitation_form_validator(&prompt.params)
                                                                       && let Some(pending) = cancel_handle.begin_elicitation(tool_id.clone(), validator)
                                                                   {
                                                                       let prompt_id = pending.id();
                                                                       let deadline = Instant::now() + TOOL_PROMPT_WAIT;
                                                                       let status = ChatStream {
                                                                           tool_status: Some(ChatStreamToolStatus {
                                                                               tool_id: tool_id.clone(),
                                                                               state: ToolCallState::NeedsInput,
                                                                           }),
                                                                           ..Default::default()
                                                                       };
                                                                       yield Event::default()
                                                                           .event(ChatStreamEvents::ToolStatus.to_string())
                                                                           .data(status.to_string());
                                                                       let required = elicitation_required_event(
                                                                           tool_id.clone(),
                                                                           prompt_id,
                                                                           &tool_ref,
                                                                           &prompt.params,
                                                                       );
                                                                       yield Event::default()
                                                                           .event("mcp_elicitation_required")
                                                                           .data(serde_json::to_string(&required).unwrap_or_else(|_| "{}".to_string()));
                                                                       let answer = tokio::select! {
                                                                           biased;
                                                                           outcome = &mut call_future => break 'active_call outcome,
                                                                           answer = tokio::time::timeout_at(deadline, pending.answer()) => {
                                                                               match answer {
                                                                                   Ok(Some(answer)) => answer,
                                                                                   Ok(None) => ElicitationAnswer::Cancel,
                                                                                   Err(_) => break 'active_call Some(Err(McpClientError::Timeout(TOOL_PROMPT_WAIT))),
                                                                               }
                                                                           }
                                                                       };
                                                                       let decision = match &answer {
                                                                           ElicitationAnswer::Accept(_) => ElicitationDecision::Accept,
                                                                           ElicitationAnswer::Decline => ElicitationDecision::Decline,
                                                                           ElicitationAnswer::Cancel => ElicitationDecision::Cancel,
                                                                       };
                                                                       resolution = Some((tool_id, prompt_id, decision));
                                                                       answer
                                                                   } else {
                                                                       ElicitationAnswer::Decline
                                                                   };
                                                                   if prompt.respond.send(answer.into_result()).is_ok()
                                                                       && let Some((tool_id, prompt_id, decision)) = resolution
                                                                   {
                                                                       yield tool_prompt_resolved(prompt_id, decision);
                                                                       if decision != ElicitationDecision::Cancel {
                                                                           let status = ChatStream {
                                                                               tool_status: Some(ChatStreamToolStatus { tool_id, state: ToolCallState::Running }),
                                                                               ..Default::default()
                                                                           };
                                                                           yield Event::default().event(ChatStreamEvents::ToolStatus.to_string()).data(status.to_string());
                                                                       }
                                                                   }
                                                               }
                                                               crate::services::mcp_elicitation::SessionMessage::Progress(update) => {
                                                                   if let Some(tool_id) = call.tool_id.clone() {
                                                                       let progress = McpToolProgress {
                                                                           tool_id,
                                                                           progress: update.progress,
                                                                           total: update.total,
                                                                           message: update.message,
                                                                       };
                                                                       yield Event::default()
                                                                           .event("mcp_tool_progress")
                                                                           .data(serde_json::to_string(&progress).unwrap_or_else(|_| "{}".to_string()));
                                                                   }
                                                               }
                                                           }
                                                       }
                                                   }
                                               };
                                               match call_outcome {
                                                   Some(Err(McpClientError::SignInRejected)) if requires_oauth => {
                                                       let failure = sign_in_rejected(&app_state, claims.user_id, tool_ref.server_id, issued.as_ref()).await;
                                                       reconnect_required = needs_reconnect(&failure);
                                                       Err(failure)
                                                   }
                                                   Some(result) => result.map_err(ToolFailure::from),
                                                   None => break 'mcp_calls,
                                               }
                                           }
                                       }
                                       None => Err(ToolFailure::new(
                                           format!("mcp server {} not connected", tool_ref.server_id),
                                           ToolCallState::Unreachable,
                                       )),
                                   }
                               };

                               if let Some(grant_key) = grant_after_success
                                   && call_result.as_ref().is_ok_and(|result| !result.is_error.unwrap_or(false))
                               {
                                   crate::services::mcp_access::grant_tool_for_chat(
                                       &app_state.database, conversation_id, claims.user_id, grant_key.0, &grant_key.1,
                                   ).await;
                                   chat_tool_grants.insert(grant_key);
                               }
                               if reconnect_required {
                                   oauth_required_seen = true;
                                   if reconnect_signalled.insert(tool_ref.server_id) {
                                       let payload = McpReconnectRequiredEvent {
                                           text: format!("Reconnect {} to continue.", tool_ref.server_name),
                                           server_id: tool_ref.server_id,
                                           server_name: tool_ref.server_name.clone(),
                                           tool_name: tool_ref.original_name.clone(),
                                           tool_call_id: call.tool_id.clone(),
                                       };
                                       yield Event::default()
                                           .event("mcp_reconnect_required")
                                           .data(serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string()));
                                   }
                               }
                               let duration_ms = exec_start.elapsed().as_millis() as i32;
                               let (output_payload, result_value, is_error, state, timeout_s) = match call_result {
                                   Ok(result) => {
                                       let result_value =
                                           serde_json::to_value(&result).unwrap_or_else(|_| json!({}));
                                       let output_payload = result
                                           .structured_content
                                           .clone()
                                           .unwrap_or_else(|| result_value.clone());
                                       let is_error = result.is_error.unwrap_or(false);
                                       let state = if is_error { ToolCallState::AppError } else { ToolCallState::Done };
                                       (output_payload, result_value, is_error, state, None)
                                   }
                                   Err(ToolFailure { error, state, timeout_s }) => {
                                       if state == ToolCallState::Declined {
                                           // A refusal is not a successful execution.
                                           let payload = json!({ "declined": true, "message": error, "is_error": true });
                                           (payload.clone(), payload, true, state, timeout_s)
                                       } else {
                                       let error_payload = if let Some(prompt) = oauth_prompt.clone() {
                                           let payload = McpOauthErrorPayload {
                                               error,
                                               is_error: true,
                                               authorization_url: prompt.authorization_url,
                                               server_id: tool_ref.server_id,
                                               server_name: prompt.server_name,
                                           };
                                           serde_json::to_value(payload)
                                               .unwrap_or_else(|_| json!({"error":"mcp oauth connection required","is_error":true}))
                                       } else {
                                           json!({
                                               "error": error,
                                               "is_error": true
                                           })
                                       };
                                       (error_payload.clone(), error_payload, true, state, timeout_s)
                                       }
                                   }
                               };

                               let execution_id = Uuid::new_v4();
                               let executed_at = Utc::now();
                               let execution = mcp_executions::ActiveModel {
                                   id: Set(execution_id),
                                   server_id: Set(tool_ref.server_id),
                                   server_name: Set(tool_ref.server_name.clone()),
                                   tool_name: Set(tool_ref.original_name.clone()),
                                   conversation_id: Set(Some(conversation_id)),
                                   user_id: Set(Some(claims.user_id)),
                                   user_email: Set(Some(claims.sub.clone())),
                                   arguments: Set(Some(args_for_call.clone())),
                                   result: Set(Some(crate::services::mcp_execution::result_for_storage(result_value.clone()))),
                                   is_error: Set(is_error),
                                   duration_ms: Set(Some(duration_ms)),
                                   executed_at: Set(executed_at),
                                   created_at: Set(Utc::now()),
                               };
                               if let Err(e) = execution.insert(&app_state.database).await {
                                   eprintln!("mcp execution insert error: {e}");
                               }

                               if let Some(id) = call.tool_id.as_ref() {
                                   completed_tr.insert(id.clone());
                               }
                               let tool_result = ChatStreamToolResult {
                                   mcp: Some(crate::dto::connector_console::McpToolResultDetails {
                                       execution_id,
                                       server_id: tool_ref.server_id,
                                       server_name: tool_ref.server_name.clone(),
                                       tool_name: tool_ref.original_name.clone(),
                                       duration_ms,
                                       executed_at,
                                   }),
                                   tool_name: Some(call.tool_name.clone()),
                                   tool_id: call.tool_id.clone(),
                                   kind: Some(ChatToolKind::Other),
                                   status: Some(if is_error { "error" } else { "success" }.to_string()),
                                   summary: Some(result_summary(&output_payload, is_error)),
                                   state: Some(state),
                                   view: (state == ToolCallState::Done)
                                       .then(|| result_view(&result_value)),
                                   duration_ms: Some(duration_ms),
                                   timeout_s,
                                   ..Default::default()
                               };
                               tool_results.push(
                                   serde_json::to_value(&tool_result).unwrap_or_else(|_| json!({})),
                               );
                               new_llm_message.tools_results = Set(tool_results.clone());
                               new_llm_message.updated_at = Set(Utc::now());
                               if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                                   persist_error = Some(error);
                                   break 'events;
                               }
                               let chat_stream = ChatStream {
                                   id:None,
                                   title:None,
                                   message_id:None, user_message_id: None,
                                   is_new:None,
                                   content:None,
                                   input_tokens:None,
                                   output_tokens:None,
                                   latency_ms:None,
                                   cost:None,
                                   event:None,
                                   tool_call:None,
                                   cached_input_tokens:None,

                                   cache_creation_tokens:None,

                                   tool_result:Some(tool_result), tool_status: None,
                               };
                               yield Event::default().event(ChatStreamEvents::ToolResult.to_string()).data(chat_stream.to_string());

                               if let Some(call_id) = call.tool_id.clone() {
                                   provider_tool_results.push(llm_plugin::ToolResult {
                                       call_id: llm_plugin::ToolCallId::new(call_id),
                                       name: call.tool_name.clone(),
                                       output: crate::services::mcp_execution::output_for_model(
                                           if via_gateway { gateway_tool_output(&result_value, is_error) } else { output_payload },
                                       ),
                                       is_error,
                                   });
                               }
                           }

                           match next_tool_round(
                               cancel_handle.is_cancelled(),
                               oauth_required_seen,
                               !provider_tool_results.is_empty(),
                           ) {
                               ToolRoundOutcome::Continue => {
                                   next_tool_results = Some(provider_tool_results);
                                   tool_round += 1;
                                   stream_should_continue = true;
                               }
                               ToolRoundOutcome::Finish => stream_finished = true,
                               ToolRoundOutcome::ReportCancel => {}
                           }
                       } else {
                           stream_finished = true;
                       }
                       break;
                       },
                       LlmStreamError::Provider(error) => {
                           let stream_err = if matches!(error.underlying(), llm_plugin::ProviderError::QuotaExhausted) {
                               ChatStreamError::ApiQuotaExhausted { provider: provider.clone() }
                           } else {
                               ChatStreamError::ProviderError {
                                   provider: provider.clone(),
                                   message: format!("provider plugin request failed ({})", provider_error_class(&error)),
                               }
                           };
                           eprintln!(
                               "provider plugin stream failed: {}",
                               provider_error_class(&error)
                           );
                           let data = serde_json::to_string(&stream_err.to_response()).unwrap_or_else(|_| "{}".to_string());
                           yield Event::default().event(ChatStreamEvents::AiError.to_string()).data(data);
                           stop_reason = Some(stop_reason_for_provider_error(&error));
                           turn_failed = true;
                           stream_finished = true;
                           break;
                       }
                   };
               }
           }
           }
           if let Some(error) = persist_error.take() {
               eprintln!("assistant message persistence error: {error}");
               yield Event::default()
                   .event(ChatStreamEvents::AiError.to_string())
                   .data(persistence_error_event_data());
               stop_reason = Some(StopReason::ServerError);
               turn_failed = true;
               stream_finished = true;
           }
           // A cancel that arrived outside the select (tool execution, DB writes) is
           // reported by the biased cancel branch on the next pass.
           if !stream_finished && cancel_handle.is_cancelled() {
               continue;
           }
           if stream_should_continue {
                   let results = next_tool_results.take();
                   match results {
                       Some(results) => {
                           usage.next_round(&results);
                           let unrecorded = usage.unrecorded_cost(cost_of);
                           let continuation = tokio::select! {
                               biased;
                               _ = cancel_handle.cancelled() => continue,
                               next = async {
                                   check_access(unrecorded).await?;
                                   Ok::<_, AppError>(provider_session.continue_with_tools(results).await)
                               } => next,
                           };
                           match continuation {
                               Ok(Ok(stream)) => {
                                   event_source = plugin_event_stream(stream);
                                   continue;
                               }
                               Err(refusal) => {
                                   usage.round_refused();
                                   yield Event::default()
                                       .event(ChatStreamEvents::AiError.to_string())
                                       .data(access_refused_event_data(&provider, &refusal));
                                   stop_reason = Some(StopReason::ProviderError);
                                   turn_failed = true;
                                   stream_finished = true;
                               }
                               Ok(Err(error)) => {
                                   usage.round_refused();
                                   eprintln!(
                                       "provider continuation failed: {}",
                                       provider_error_class(&error)
                                   );
                                   let stream_err = ChatStreamError::ConnectionFailed {
                                       provider: provider.clone(),
                                   };
                                   let data = serde_json::to_string(&stream_err.to_response())
                                       .unwrap_or_else(|_| "{}".to_string());
                                   yield Event::default()
                                       .event(ChatStreamEvents::AiError.to_string())
                                       .data(data);
                                   stop_reason = Some(stop_reason_for_provider_error(&error));
                                   turn_failed = true;
                                   stream_finished = true;
                               }
                           }
                       }
                       None => stream_finished = true,
                   }
           }

           if !stream_should_continue && !stream_finished {
               stream_finished = true;
           }

           if stream_finished {
               // A turn that stopped early is charged from estimates where the provider sent no usage.
               let end = match stop_reason {
                   None => TurnEnd::Completed,
                   Some(StopReason::ProviderError) => TurnEnd::Refused,
                   Some(_) => TurnEnd::Interrupted,
               };
               let totals = usage.ended_as(end);
               let token_cost = usage.charge(usage.cost_as(end, cost_of));
               let message_cost = token_cost + image_gen_cost;
               new_llm_message.request_tokens = Set(totals.input);
               new_llm_message.response_tokens = Set(totals.output);
               new_llm_message.total_tokens = Set(totals.total);
               new_llm_message.cost = Set(token_cost);
               if totals.estimated {
                   let metadata = new_llm_message.metadata.clone().take().flatten();
                   new_llm_message.metadata = Set(Some(with_usage_estimated(metadata)));
               }
               if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                   eprintln!("assistant message usage save error: {error}");
               }
               if let Ok(Some(conversation)) = conversations::Entity::find_by_id(conversation_id.clone())
                 .one(&app_state.database)
                 .await
                {
                 let mut active_conversation = conversation.clone().into_active_model();
                 active_conversation.total_tokens = Set(conversation.total_tokens + totals.total as i64);
                 active_conversation.total_cost = Set(conversation.total_cost + message_cost);
                 active_conversation.updated_at = Set(Utc::now());
                 let _ = active_conversation.update(&app_state.database).await;
               }
               refresh_spender_budget(&app_state, claims.user_id).await;
               if !message_content.trim().is_empty() {
                   embedding_targets.push(EmbeddingTarget {
                       message_id: new_message_id,
                       conversation_id,
                       role: ChatRole::Assistant,
                       content: message_content.clone(),
                       created_at: assistant_created_at,
                   });
               }
               // Flush any tool calls that were emitted to the client but never got a result.
               // Happens when the stream errors or is cancelled mid-execution.
               // The limit message is ours, so it skips the sanitizer that hides connector error text.
               let limit_message = tool_limit_reached.then(|| {
                   format!("Not run: this reply reached its limit of {max_tool_rounds} tool rounds")
               });
               for (tool_id, tool_name) in emitted_tc.iter() {
                   if !completed_tr.contains(tool_id) {
                       let is_code = mcp_tool_lookup.get(tool_name).is_some_and(|tool| tool.builtin.is_some());
                       let failed = ChatStreamToolResult {
                           mcp: None,
                           tool_name: Some(tool_name.clone()),
                           tool_id: Some(tool_id.clone()),
                           kind: Some(if is_code { ChatToolKind::Code } else { ChatToolKind::Other }),
                           status: Some("error".to_string()),
                           summary: Some(match &limit_message {
                               Some(text) => fixed_summary(text.clone()),
                               None => result_summary(&json!({"error": "Tool execution did not complete"}), true),
                           }),
                           state: Some(ToolCallState::Stopped),
                           ..Default::default()
                       };
                       tool_results.push(stored_tool_result(&failed));
                       new_llm_message.tools_results = Set(tool_results.clone());
                       let chat_stream = ChatStream {
                           id: None, title: None, message_id: None, user_message_id: None, is_new: None,
                           content: None, input_tokens: None, output_tokens: None,
                           cached_input_tokens: None, cache_creation_tokens: None,
                           latency_ms: None, cost: None, event: None, tool_call: None,
                           tool_result: Some(failed), tool_status: None,
                       };
                       yield Event::default().event(ChatStreamEvents::ToolResult.to_string()).data(chat_stream.to_string());
                   }
               }
               if let Some(reason) = stop_reason {
                   let metadata = new_llm_message.metadata.clone().take().flatten();
                   new_llm_message.metadata = Set(Some(with_stop_reason(metadata, reason)));
               }
               new_llm_message.updated_at = Set(Utc::now());
               match save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                   Ok(_) => {
                       content_checkpoint.saved(Instant::now());
                       content_checkpoint.finish();
                   }
                   Err(error) => {
                       eprintln!("assistant message final save error: {error}");
                       content_checkpoint.fail_with(stop_reason.unwrap_or(StopReason::ServerError));
                       if !turn_failed {
                           yield Event::default()
                               .event(ChatStreamEvents::AiError.to_string())
                               .data(persistence_error_event_data());
                       }
                       yield Event::default()
                           .event(ChatStreamEvents::ResponseStopped.to_string())
                           .data(response_stopped_event_data(
                               new_message_id,
                               stop_reason.unwrap_or(StopReason::ServerError),
                           ));
                       yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                       return;
                   }
               }
               let (remaining, flush_events) = artifact_parser.flush();
               if !remaining.is_empty() {
                   let chat_stream = ChatStream {
                       content: Some(remaining),
                       id: None, title: None, message_id: None, user_message_id: None, is_new: None,
                       input_tokens: None, output_tokens: None,
                       cached_input_tokens: None, cache_creation_tokens: None,
                       latency_ms: None, cost: None,
                       event: None, tool_call: None, tool_result: None, tool_status: None,
                   };
                   yield Event::default().event(ChatStreamEvents::Delta.to_string()).data(chat_stream.to_string());
               }
               for flush_event in flush_events {
                   match flush_event {
                       ArtifactParseEvent::Delta { id, chunk } => {
                           if let Some(acc) = artifact_accumulator.get_mut(&id) {
                               acc.content.push_str(&chunk);
                           }
                           if let Ok(data) = serde_json::to_string(&json!({ "id": id, "chunk": chunk })) {
                               yield Event::default().event(ChatStreamEvents::ArtifactDelta.to_string()).data(data);
                           }
                       }
                       ArtifactParseEvent::End { id } => {
                           if let Ok(data) = serde_json::to_string(&json!({ "id": id })) {
                               yield Event::default().event(ChatStreamEvents::ArtifactEnd.to_string()).data(data);
                           }
                       }
                       ArtifactParseEvent::Start { .. } => {}
                   }
               }
               if !artifact_accumulator.is_empty() {
                   let mut saved_artifacts: Vec<serde_json::Value> = Vec::new();
                   for (stream_id, acc) in artifact_accumulator.drain() {
                       let artifact_id = stream_id.parse::<Uuid>().unwrap_or_else(|_| Uuid::new_v4());
                       let file_id = Uuid::new_v4();
                       let ext = content_type_to_ext(&acc.content_type);
                       let safe_title = acc.title.chars().map(|c| match c {
                           '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                           other => other,
                       }).collect::<String>();
                       let filename = format!("{}.{}", safe_title, ext);
                       if safe_file_name(&filename).is_none() {
                           eprintln!("artifact file name is invalid");
                           continue;
                       }
                       let stored_file = store_file_bytes(
                           &app_state.database,
                           &app_state.settings.file_storage_root,
                           claims.user_id,
                           FileWrite {
                               id: file_id,
                               category: StorageCategory::Artifact,
                               name: &filename,
                               content_type: &acc.content_type,
                               bytes: acc.content.as_bytes(),
                               content_sha256: None,
                               description: Some(format!("Artifact: {}", acc.title)),
                               metadata: None,
                           },
                       ).await;
                       if let Err(e) = stored_file {
                           eprintln!("artifact file save error: {e:?}");
                           continue;
                       }
                       let new_artifact = crate::models::artifacts::ActiveModel {
                           id: Set(artifact_id),
                           file_id: Set(file_id),
                           message_id: Set(new_message_id),
                           conversation_id: Set(conversation_id),
                           title: Set(acc.title.clone()),
                           content_type: Set(acc.content_type.clone()),
                           created_at: Set(Utc::now()),
                           updated_at: Set(Utc::now()),
                       };
                       if let Err(e) = new_artifact.insert(&app_state.database).await {
                           eprintln!("artifact db insert error: {e}");
                           continue;
                       }
                       saved_artifacts.push(json!({
                           "id": artifact_id,
                           "file_id": file_id,
                           "title": acc.title,
                           "content_type": acc.content_type,
                       }));
                       if let Ok(data) = serde_json::to_string(&ArtifactSavedPayload {
                           id: artifact_id,
                           file_id,
                           title: acc.title.clone(),
                           content_type: acc.content_type.clone(),
                       }) {
                           yield Event::default().event(ChatStreamEvents::ArtifactSaved.to_string()).data(data);
                       }
                   }
                   if !saved_artifacts.is_empty() {
                       let metadata = json!({
                           "webSearch": req.web_search,
                           "artifacts": saved_artifacts,
                           "cachedInputTokens": totals.cached_input,
                           "cacheCreationTokens": totals.cache_creation,
                       });
                       let metadata = if totals.estimated {
                           with_usage_estimated(Some(metadata))
                       } else {
                           metadata
                       };
                       new_llm_message.metadata = Set(Some(match stop_reason {
                           Some(reason) => with_stop_reason(Some(metadata), reason),
                           None => metadata,
                       }));
                       new_llm_message.updated_at = Set(Utc::now());
                       if let Err(error) = save_reply(&app_state.database, claims.user_id, &new_llm_message).await {
                           eprintln!("assistant message artifact list save error: {error}");
                       }
                   }
               }
               let finished_event = ChatStream {
                   id: None,
                   title: None,
                   message_id: Some(new_message_id), user_message_id: None,
                   is_new: None,
                   content: None,
                   input_tokens: Some(totals.input),
                   output_tokens: Some(totals.output),
                   cached_input_tokens: (totals.cached_input > 0).then_some(totals.cached_input),
                   cache_creation_tokens: (totals.cache_creation > 0).then_some(totals.cache_creation),
                   latency_ms: Some(latency),
                   cost: message_cost.to_f32(),
                   event: None,
                   tool_call: None,
                   tool_result: None, tool_status: None,
               };
               let mut turn_visible = edit_in_progress.is_none()
                   && matches!(is_shown(&app_state.database, new_message_id).await, Ok(true));
               if !turn_failed && let Some(edit) = edit_in_progress.take() {
                   match edit.commit(&app_state.database).await {
                       Ok(EditStatus::Current) => turn_visible = true,
                       // A newer edit claimed the conversation, so this one stays hidden.
                       Ok(EditStatus::Superseded) => {
                           if stop_reason.is_none() {
                               stop_reason = Some(StopReason::UserEdited);
                               record_stop_reason(&app_state.database, new_message_id, StopReason::UserEdited).await;
                           }
                       }
                       Err(error) => {
                           eprintln!("edit commit error: {error:?}");
                           yield Event::default()
                               .event(ChatStreamEvents::AiError.to_string())
                               .data(persistence_error_event_data());
                           yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
                           break;
                       }
                   }
               }
               // An edit's messages only become visible at commit, so indexing and the summary
               // update run after it, and not at all for an edit that didn't commit.
               if turn_visible && app_state.settings.rag.enabled {
                   let do_embed = app_state.settings.rag.retrieval_enabled;
                   let do_summary = app_state.settings.rag.summary_enabled && !via_gateway;
                   if do_embed || do_summary {
                       let targets = std::mem::take(&mut embedding_targets);
                       let state = app_state.clone();
                       let provider_clone = provider.clone();
                       let model_clone = model_name.clone();
                       let owner = claims.user_id;
                       tokio::spawn(async move {
                           if do_embed && let Err(error) = embed_messages(&state, owner, targets).await { eprintln!("message indexing failed: {error:?}"); }
                           if do_summary && let Err(error) = update_conversation_summary(&state, owner, conversation_id, &provider_clone, &model_clone).await { eprintln!("conversation summary failed: {error:?}"); }
                       });
                   }
               }
               if let Some(reason) = stop_reason {
                   yield Event::default()
                       .event(ChatStreamEvents::ResponseStopped.to_string())
                       .data(response_stopped_event_data(new_message_id, reason));
               }
               yield Event::default().event(ChatStreamEvents::StreamFinished.to_string()).data(finished_event.to_string());
               yield Event::default().event(ChatStreamEvents::Done.to_string()).data("{}");
               break;
           }
       }
    };
    let sse_response =
        Sse::new(deliver_reply(record(recorded_feed, sse_stream))).keep_alive(KeepAlive::new());
    Ok(sse_response)
}
