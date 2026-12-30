// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use axum::{Json, http::StatusCode, response::sse::Event};
use rmcp::model::ElicitRequestParams;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    dto::chat_stream::{
        ElicitationDecision, ElicitationMode, ElicitationResponseRequest, McpApprovalRequired,
        McpElicitationRequired, ToolCallState, ToolDecisionRequest, ToolPromptAnswer,
    },
    error::AppError,
    services::{
        connector_tool_summary::ToolFailure, conversation_access::ensure_message_owner,
        mcp_elicitation::ElicitationAnswer, mcp_tools::McpToolDescriptor,
    },
    state::{AppState, PromptDelivery},
};

pub const TOOL_PROMPT_WAIT: Duration = Duration::from_secs(90);

pub async fn answer_approval(
    state: &AppState,
    user_id: Uuid,
    message_id: Uuid,
    request: ToolDecisionRequest,
) -> Result<PromptDelivery, AppError> {
    ensure_message_owner(&state.database, message_id, user_id).await?;
    Ok(state
        .record_tool_decision(
            message_id,
            request.prompt_id,
            &request.tool_id,
            request.decision,
        )
        .await)
}

pub async fn answer_elicitation(
    state: &AppState,
    user_id: Uuid,
    message_id: Uuid,
    request: ElicitationResponseRequest,
) -> Result<PromptDelivery, AppError> {
    ensure_message_owner(&state.database, message_id, user_id).await?;
    let answer = match request.decision {
        ElicitationDecision::Accept => {
            ElicitationAnswer::Accept(request.content.unwrap_or_else(|| json!({})))
        }
        ElicitationDecision::Decline => ElicitationAnswer::Decline,
        ElicitationDecision::Cancel => ElicitationAnswer::Cancel,
    };
    Ok(state
        .record_elicitation(message_id, request.prompt_id, &request.tool_id, answer)
        .await)
}

pub fn answer_response(delivery: PromptDelivery) -> (StatusCode, Json<ToolPromptAnswer>) {
    let (status, accepted, error) = match delivery {
        PromptDelivery::Delivered => (StatusCode::ACCEPTED, true, None),
        PromptDelivery::Closed => (StatusCode::CONFLICT, false, None),
        PromptDelivery::InvalidAnswer => (
            StatusCode::UNPROCESSABLE_ENTITY,
            false,
            Some("invalid_mcp_prompt_answer".to_string()),
        ),
    };
    (status, Json(ToolPromptAnswer { accepted, error }))
}

pub fn prompt_resolved_event(prompt_id: Uuid, decision: impl serde::Serialize) -> Event {
    Event::default()
        .event("mcp_prompt_resolved")
        .data(json!({ "prompt_id": prompt_id, "decision": decision }).to_string())
}

pub fn unanswered_approval() -> ToolFailure {
    ToolFailure {
        error: "The user did not answer in time, so this step did not run. Do not retry it."
            .to_string(),
        state: ToolCallState::TimedOut,
        timeout_s: Some(TOOL_PROMPT_WAIT.as_secs()),
    }
}

pub fn approval_required(
    tool_id: String,
    prompt_id: Uuid,
    tool: &McpToolDescriptor,
    arguments: Value,
) -> McpApprovalRequired {
    McpApprovalRequired {
        tool_id,
        prompt_id,
        server_id: tool.server_id,
        server_name: tool.server_name.clone(),
        action: tool
            .title
            .clone()
            .unwrap_or_else(|| tool.original_name.clone()),
        access: if tool.destructive_hint == Some(true) {
            "Deletes data".to_string()
        } else {
            "May change data".to_string()
        },
        arguments,
    }
}

pub fn elicitation_required(
    tool_id: String,
    prompt_id: Uuid,
    tool: &McpToolDescriptor,
    params: &ElicitRequestParams,
) -> McpElicitationRequired {
    let (mode, message, requested_schema, url) = match params {
        ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => (
            ElicitationMode::Form,
            message.clone(),
            serde_json::to_value(requested_schema).ok(),
            None,
        ),
        ElicitRequestParams::UrlElicitationParams { message, url, .. } => (
            ElicitationMode::Url,
            message.clone(),
            None,
            Some(url.clone()),
        ),
        // rmcp may add modes; the user can still decline or cancel one we don't know.
        _ => (
            ElicitationMode::Form,
            "This step needs your input.".to_string(),
            None,
            None,
        ),
    };
    McpElicitationRequired {
        tool_id,
        prompt_id,
        server_id: tool.server_id,
        server_name: tool.server_name.clone(),
        mode,
        message,
        requested_schema,
        url,
    }
}

pub fn elicitation_form_validator(
    params: &ElicitRequestParams,
) -> Result<Option<jsonschema::Validator>, ()> {
    let ElicitRequestParams::FormElicitationParams {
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
