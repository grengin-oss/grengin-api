// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SnapshotContent {
    Configuration,
    Chat,
    Prompt,
}

pub struct RedactedSnapshots {
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub changed_fields: Vec<String>,
}

impl SnapshotContent {
    fn of_stored(resource_type: Option<&str>) -> Self {
        match resource_type {
            Some("conversation" | "message") => Self::Chat,
            Some("role_prompt" | "user_prompt_preference") => Self::Prompt,
            _ => Self::Configuration,
        }
    }
}

// Entries written by an older version were redacted by its rules, or not at all, so every entry
// is redacted again when it is read.
pub fn redact_stored_details(mut details: Value, resource_type: Option<&str>) -> Value {
    let content = SnapshotContent::of_stored(resource_type);
    for side in ["before", "after"] {
        if let Some(snapshot) = details.get_mut(side) {
            *snapshot = sanitize_value(snapshot.take(), content);
        }
    }
    if let Some(query) = details.get("query").and_then(Value::as_str) {
        details["query"] = redact_query(query).into();
    }
    if let (Some(route), Some(path)) = (
        details.get("route").and_then(Value::as_str),
        details.get("path").and_then(Value::as_str),
    ) {
        details["path"] = redact_path_credentials(route, path).into();
    }
    details
}

// Diff before redacting so a changed title or rotated key still shows up in changed_fields.
pub fn redact_snapshots(
    before: Option<Value>,
    after: Option<Value>,
    content: SnapshotContent,
) -> RedactedSnapshots {
    let changed_fields = compute_changed_fields(before.as_ref(), after.as_ref());
    RedactedSnapshots {
        before: before.map(|value| sanitize_value(value, content)),
        after: after.map(|value| sanitize_value(value, content)),
        changed_fields,
    }
}

fn compute_changed_fields(before: Option<&Value>, after: Option<&Value>) -> Vec<String> {
    match (before, after) {
        (None, None) => Vec::new(),
        (Some(b), Some(a)) if b == a => Vec::new(),
        (Some(Value::Object(before_obj)), Some(Value::Object(after_obj))) => {
            let mut keys = BTreeSet::new();
            for key in before_obj.keys() {
                keys.insert(key.to_string());
            }
            for key in after_obj.keys() {
                keys.insert(key.to_string());
            }
            keys.into_iter()
                .filter(|key| before_obj.get(key) != after_obj.get(key))
                .collect()
        }
        _ => vec!["_state".to_string()],
    }
}

fn sanitize_value(value: Value, content: SnapshotContent) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, value) in map {
                if is_sensitive_key(&key, &value, content) {
                    out.insert(key, Value::String("[REDACTED]".to_string()));
                } else {
                    out.insert(key, sanitize_value(value, content));
                }
            }
            Value::Object(out)
        }
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| sanitize_value(value, content))
                .collect(),
        ),
        other => other,
    }
}

pub fn redact_path_credentials(route: &str, path: &str) -> String {
    let template = route.split('/').collect::<Vec<_>>();
    path.split('/')
        .enumerate()
        .map(|(index, segment)| {
            if template
                .get(index)
                .and_then(|parameter| parameter.strip_prefix('{'))
                .and_then(|parameter| parameter.strip_suffix('}'))
                .is_some_and(|name| is_credential_key(&normalize_key(name)))
                || (index == 2 && path.starts_with("/share/"))
            {
                "[REDACTED]"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

pub fn redact_query(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            let key = pair.split_once('=').map_or(pair, |(key, _)| key);
            let decoded = url::form_urlencoded::parse(pair.as_bytes())
                .next()
                .map(|(key, _)| key.into_owned())
                .unwrap_or_default();
            let normalized = normalize_key(&decoded);
            // OAuth callbacks carry the authorization code or a signed proxy assertion here.
            if is_credential_key(&normalized) || matches!(normalized.as_str(), "code" | "assertion")
            {
                format!("{key}=[REDACTED]")
            } else {
                pair.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn is_sensitive_key(key: &str, value: &Value, content: SnapshotContent) -> bool {
    let key = normalize_key(key);
    let is_token_count = key.ends_with("tokens") && value.is_number();
    (!is_token_count && is_credential_key(&key))
        || is_configuration_key(&key)
        || (content == SnapshotContent::Chat && is_chat_content_key(&key))
        || (content == SnapshotContent::Prompt && is_prompt_content_key(&key))
}

fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_credential_key(key: &str) -> bool {
    [
        "password",
        "secret",
        "token",
        "apikey",
        "authorization",
        "cookie",
        "confirmationcode",
        "connectiongrant",
        "privatekey",
        "credential",
    ]
    .iter()
    .any(|sensitive| key.contains(sensitive))
}

// Free-form settings of connectors, AI engines and SSO providers. People paste credentials into
// them under any name: a custom header, a query parameter, an endpoint. changed_fields still says
// they changed.
fn is_configuration_key(key: &str) -> bool {
    matches!(
        key,
        "connectionconfig"
            | "pluginconfig"
            | "url"
            | "baseurloverride"
            | "statusmessage"
            | "apiheaders"
            | "authorizationparams"
    )
}

// Titles and file names are derived from or supplied with the chat, so they are content too.
fn is_chat_content_key(key: &str) -> bool {
    matches!(
        key,
        "messagecontent" | "toolscalls" | "toolsresults" | "title" | "name" | "base64" | "prompt"
    )
}

// System and custom prompts can carry personal or confidential text, so only their
// labels and flags are kept.
fn is_prompt_content_key(key: &str) -> bool {
    matches!(key, "prompttext" | "customprompttext" | "variables")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn credential_path_parameters_are_matched_by_normalized_name() {
        assert_eq!(
            redact_path_credentials("/example/{api_key}/action", "/example/sk-live/action"),
            "/example/[REDACTED]/action"
        );
        assert_eq!(
            redact_path_credentials("/example/{Connection-Grant}/x", "/example/grant/x"),
            "/example/[REDACTED]/x"
        );
        assert_eq!(
            redact_path_credentials("/admin/users/{user_id}", "/admin/users/42"),
            "/admin/users/42"
        );
    }

    #[test]
    fn sso_free_form_settings_are_redacted() {
        let value = json!({"configuration": {"oauth2": {"apiHeaders": {"X-Vendor": "s"}}, "authorizationParams": {"key": "s"}}});
        let redacted = redact_snapshots(None, Some(value), SnapshotContent::Configuration)
            .after
            .unwrap();
        assert!(!redacted.to_string().contains("\"s\""), "{redacted}");
    }

    const REDACTED: &str = "[REDACTED]";

    fn message_snapshot() -> Value {
        json!({
            "id": "5f0c3c2e-1111-4222-8333-944445555666",
            "role": "assistant",
            "messageContent": "Here is the patient summary",
            "modelName": "gpt-4o",
            "requestTokens": 120,
            "responseTokens": 80,
            "totalTokens": 200,
            "toolsCalls": [{"name": "search_records", "arguments": "{\"patient\":\"Jane\"}"}],
            "toolsResults": [{"output": "Jane Doe, DOB 1980-01-01"}],
            "metadata": {
                "webSearch": false,
                "cachedInputTokens": 10,
                "files": [{"id": "f1", "name": "jane_doe_labs.pdf", "type": "application/pdf", "base64": "JVBERi0x"}],
                "artifacts": [{"id": "a1", "title": "Jane's treatment plan", "content_type": "text/markdown"}]
            }
        })
    }

    #[test]
    fn message_snapshot_redacts_text_tool_calls_and_tool_results() {
        let out = sanitize_value(message_snapshot(), SnapshotContent::Chat);
        assert_eq!(out["messageContent"], REDACTED);
        assert_eq!(out["toolsCalls"], REDACTED);
        assert_eq!(out["toolsResults"], REDACTED);
    }

    #[test]
    fn message_snapshot_redacts_attachment_names_inline_data_and_artifact_titles() {
        let out = sanitize_value(message_snapshot(), SnapshotContent::Chat);
        assert_eq!(out["metadata"]["files"][0]["name"], REDACTED);
        assert_eq!(out["metadata"]["files"][0]["base64"], REDACTED);
        assert_eq!(out["metadata"]["files"][0]["type"], "application/pdf");
        assert_eq!(out["metadata"]["artifacts"][0]["title"], REDACTED);
        assert_eq!(
            out["metadata"]["artifacts"][0]["content_type"],
            "text/markdown"
        );
    }

    #[test]
    fn message_snapshot_keeps_token_counts_and_model_metadata() {
        let out = sanitize_value(message_snapshot(), SnapshotContent::Chat);
        assert_eq!(out["requestTokens"], 120);
        assert_eq!(out["responseTokens"], 80);
        assert_eq!(out["totalTokens"], 200);
        assert_eq!(out["metadata"]["cachedInputTokens"], 10);
        assert_eq!(out["modelName"], "gpt-4o");
        assert_eq!(out["role"], "assistant");
    }

    #[test]
    fn conversation_snapshot_redacts_title_but_keeps_usage() {
        let snapshot = json!({
            "title": "Divorce settlement questions",
            "modelName": "gpt-4o",
            "totalTokens": 4200,
            "messageCount": 6,
            "metadata": {"titleGenerationUsage": {"model": "gpt-4o", "inputTokens": 30, "outputTokens": 8}}
        });
        let out = sanitize_value(snapshot, SnapshotContent::Chat);
        assert_eq!(out["title"], REDACTED);
        assert_eq!(out["totalTokens"], 4200);
        assert_eq!(out["messageCount"], 6);
        assert_eq!(out["metadata"]["titleGenerationUsage"]["inputTokens"], 30);
        assert_eq!(out["metadata"]["titleGenerationUsage"]["model"], "gpt-4o");
    }

    #[test]
    fn configuration_snapshot_keeps_titles_and_names() {
        let notification = json!({"title": "Budget 80% used", "body": "Engineering is at 80%"});
        let department = json!({"name": "Engineering", "description": "Platform team"});
        assert_eq!(
            sanitize_value(notification.clone(), SnapshotContent::Configuration),
            notification
        );
        assert_eq!(
            sanitize_value(department.clone(), SnapshotContent::Configuration),
            department
        );
    }

    #[test]
    fn credentials_are_redacted_in_every_snapshot() {
        let snapshot = json!({
            "password": "hash",
            "mfaSecret": "totp",
            "clientSecret": "s3cret",
            "apiKey": "sk-live",
            "accessToken": "at",
            "refreshToken": "rt",
            "cookie": "session=1",
            "connectionConfig": {
                "headers": {"Authorization": "Bearer x", "X-Api-Key": "k"},
                "env": {"GITHUB_TOKEN": "ghp"}
            }
        });
        for content in [
            SnapshotContent::Configuration,
            SnapshotContent::Chat,
            SnapshotContent::Prompt,
        ] {
            let out = sanitize_value(snapshot.clone(), content);
            for key in [
                "password",
                "mfaSecret",
                "clientSecret",
                "apiKey",
                "accessToken",
                "refreshToken",
                "cookie",
            ] {
                assert_eq!(out[key], REDACTED, "{key} must be redacted");
            }
            assert_eq!(out["connectionConfig"], REDACTED);
        }
    }

    #[test]
    fn token_named_text_values_stay_redacted() {
        let snapshot = json!({"bearerTokens": "abc.def", "maxTokens": 4096});
        let out = sanitize_value(snapshot, SnapshotContent::Configuration);
        assert_eq!(out["bearerTokens"], REDACTED);
        assert_eq!(out["maxTokens"], 4096);
    }

    #[test]
    fn changed_fields_report_redacted_changes_without_their_values() {
        let before = json!({"title": "Old private title", "apiKey": "old", "pinned": false});
        let after = json!({"title": "New private title", "apiKey": "new", "pinned": false});
        let out = redact_snapshots(Some(before), Some(after), SnapshotContent::Chat);
        assert_eq!(out.changed_fields, vec!["apiKey", "title"]);
        let before = out.before.expect("before snapshot");
        let after = out.after.expect("after snapshot");
        assert_eq!(before["title"], REDACTED);
        assert_eq!(after["title"], REDACTED);
        assert_eq!(after["apiKey"], REDACTED);
        assert_eq!(after["pinned"], false);
    }

    #[test]
    fn oauth_callback_query_hides_code_and_assertion() {
        assert_eq!(
            redact_query("code=4%2F0Ab&state=xyz&assertion=eyJhbGci.eyJzdWIi.sig"),
            "code=[REDACTED]&state=xyz&assertion=[REDACTED]"
        );
    }

    #[test]
    fn credential_named_query_params_are_redacted_and_others_kept() {
        assert_eq!(
            redact_query("access_token=abc&page=2&archived&api-key=k"),
            "access_token=[REDACTED]&page=2&archived&api-key=[REDACTED]"
        );
    }

    #[test]
    fn connector_receipts_grants_and_encoded_keys_never_survive_query_redaction() {
        assert_eq!(
            redact_query(
                "confirmation_code=receipt&confirmation%5Fcode=receipt&connection_grant=grant&private-key=key&page=2"
            ),
            "confirmation_code=[REDACTED]&confirmation%5Fcode=[REDACTED]&connection_grant=[REDACTED]&private-key=[REDACTED]&page=2"
        );
    }

    #[test]
    fn role_prompt_snapshot_redacts_prompt_text_and_variables_but_keeps_labels() {
        let snapshot = json!({
            "id": "4f1c",
            "name": "HR assistant",
            "promptText": "Employee Jane Doe is on medical leave; never mention it.",
            "variables": {"employee": "Jane Doe"},
            "isSystem": false,
            "usageCount": 3
        });
        let out = sanitize_value(snapshot, SnapshotContent::Prompt);
        assert_eq!(out["promptText"], REDACTED);
        assert_eq!(out["variables"], REDACTED);
        assert_eq!(out["name"], "HR assistant");
        assert_eq!(out["isSystem"], false);
        assert_eq!(out["usageCount"], 3);
    }

    #[test]
    fn user_prompt_preference_redacts_custom_text_but_keeps_selection() {
        let snapshot = json!({
            "promptId": "9b2e",
            "customPromptText": "I am recovering from surgery, keep answers short.",
            "isActive": true
        });
        let out = sanitize_value(snapshot, SnapshotContent::Prompt);
        assert_eq!(out["customPromptText"], REDACTED);
        assert_eq!(out["promptId"], "9b2e");
        assert_eq!(out["isActive"], true);
    }

    #[test]
    fn prompt_text_changes_are_reported_without_their_values() {
        let before = json!({"name": "Support", "promptText": "Old instructions"});
        let after = json!({"name": "Support", "promptText": "New instructions"});
        let out = redact_snapshots(Some(before), Some(after), SnapshotContent::Prompt);
        assert_eq!(out.changed_fields, vec!["promptText"]);
        assert_eq!(out.after.expect("after snapshot")["promptText"], REDACTED);
    }

    #[test]
    fn configuration_snapshots_keep_fields_named_like_prompt_text() {
        let out = sanitize_value(
            json!({"variables": {"region": "eu"}}),
            SnapshotContent::Configuration,
        );
        assert_eq!(out["variables"]["region"], "eu");
    }

    #[test]
    fn free_form_settings_are_hidden_but_reported_as_changed() {
        let connector = |header: &str| {
            json!({
                "name": "CRM",
                "enabled": true,
                "connectionConfig": {"transport_config": {"headers": {"X-Custom": header}}},
                "url": "https://mcp.example/s3cret",
                "statusMessage": "GET https://mcp.example/s3cret failed"
            })
        };
        let out = redact_snapshots(
            Some(connector("s3cret-1")),
            Some(connector("s3cret-2")),
            SnapshotContent::Configuration,
        );
        assert_eq!(out.changed_fields, vec!["connectionConfig"]);
        let after = out.after.expect("after snapshot");
        assert!(!after.to_string().contains("s3cret"));
        assert_eq!(after["name"], "CRM");
        assert_eq!(after["enabled"], true);
        let engine = sanitize_value(
            json!({
                "engineKey": "custom",
                "pluginConfig": {"manifest": {"headers": {"X-Custom": "s3cret"}}},
                "baseUrlOverride": "https://s3cret.example"
            }),
            SnapshotContent::Configuration,
        );
        assert!(!engine.to_string().contains("s3cret"));
        assert_eq!(engine["engineKey"], "custom");
    }

    #[test]
    fn entries_written_by_an_older_version_are_redacted_when_read() {
        let stored = |resource_type, snapshot: Value| {
            redact_stored_details(
                json!({
                    "route": "/share/{token}/fork",
                    "path": "/share/s3cret/fork",
                    "query": "code=s3cret&page=2",
                    "status_code": 200,
                    "before": snapshot,
                    "after": null,
                    "changed_fields": ["connectionConfig"]
                }),
                resource_type,
            )
        };
        for (resource_type, snapshot) in [
            (
                Some("mcp_server"),
                json!({"connectionConfig": {"headers": {"X-Custom": "s3cret"}}}),
            ),
            (Some("message"), json!({"messageContent": "s3cret"})),
            (Some("conversation"), json!({"title": "s3cret"})),
            (Some("role_prompt"), json!({"promptText": "s3cret"})),
            (
                Some("user_prompt_preference"),
                json!({"customPromptText": "s3cret"}),
            ),
            (None, json!({"apiKey": "s3cret"})),
        ] {
            let out = stored(resource_type, snapshot);
            assert!(!out.to_string().contains("s3cret"), "{out}");
            assert_eq!(out["status_code"], 200);
            assert_eq!(out["query"], "code=[REDACTED]&page=2");
            assert_eq!(out["after"], Value::Null);
            assert_eq!(out["changed_fields"], json!(["connectionConfig"]));
            assert_eq!(redact_stored_details(out.clone(), resource_type), out);
        }
        let erased = json!({"gdpr_redacted": true});
        assert_eq!(redact_stored_details(erased.clone(), None), erased);
    }
}
