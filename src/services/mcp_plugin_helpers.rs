// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashMap, sync::LazyLock, time::Duration};

pub use crate::services::mcp_plugin_config::{compile_plugin, plugin_tools};
use chrono::Utc;
use connector_plugin::{CompiledConnector, ConnectorAuth};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, Iterable, QueryFilter, QuerySelect, Set,
    TransactionTrait, TryIntoModel,
};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::mcp::{McpCredentialRequest, McpSyncResult, McpUserConnection},
    error::AppError,
    models::{
        connectors, mcp_access_policies, mcp_connections, mcp_oauth_states, mcp_server_tools,
        mcp_servers::{self, McpTransportType},
        mcp_tools, pending_starter_connectors, project_mcp_servers,
    },
    services::{
        auth_audit::record_auth_event, mcp_oauth::OAuthRefreshLocks, mcp_tools::sanitize_tool_name,
    },
    state::SharedState,
};

static CONFIG_LOCKS: LazyLock<OAuthRefreshLocks> = LazyLock::new(OAuthRefreshLocks::default);
static CREDENTIAL_LIMITER: LazyLock<crate::services::connector_limits::ConnectorStartLimiter> =
    LazyLock::new(crate::services::connector_limits::ConnectorStartLimiter::default);

pub async fn save_credential(
    state: &SharedState,
    user: Uuid,
    id: Uuid,
    request: McpCredentialRequest,
) -> Result<McpUserConnection, crate::services::connector_broker::ConnectorError> {
    use crate::services::connector_broker::{BrokerIssue, ConnectorError as ApiError};
    CREDENTIAL_LIMITER
        .admit(user, std::time::Instant::now())
        .map_err(|retry| ApiError::Broker(BrokerIssue::RateLimited(retry)))?;
    if request.credential.is_empty()
        || request.credential.len() > 16384
        || request
            .credential
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
        || request
            .expires_at
            .is_some_and(|expiry| expiry <= Utc::now())
    {
        return Err(ApiError::Broker(BrokerIssue::InvalidRequest));
    }
    let _config = tokio::time::timeout(Duration::from_secs(5), CONFIG_LOCKS.lock(Uuid::nil(), id))
        .await
        .map_err(|_| AppError::ServiceTemporarilyUnavailable)?;
    let _connection = state.mcp_refresh_locks.lock(user, id).await;
    let server = crate::services::mcp_helpers::require_server_access(state, user, id).await?;
    let plugin = compile_plugin(
        &server.connection_config,
        server.transport_type,
        server.url.as_deref(),
    )
    .map_err(|_| AppError::ResourceNotFound)?
    .ok_or(AppError::ResourceNotFound)?;
    if plugin.manifest().auth != ConnectorAuth::ApiKey {
        return Err(AppError::ResourceNotFound.into());
    }
    let transaction = state
        .database
        .begin()
        .await
        .map_err(|_| AppError::DbTimeout)?;
    crate::services::mcp_helpers::store_oauth_tokens_with(
        &transaction,
        &state.settings.auth.app_key,
        user,
        id,
        &server.name,
        crate::services::mcp_client::McpOAuthTokens {
            access_token: request.credential,
            refresh_token: None,
            expires_at: request.expires_at,
            token_type: None,
            scopes: vec![],
        },
    )
    .await?;
    record_auth_event(
        &transaction,
        "mcp.credential_saved",
        Some(user),
        serde_json::json!({"server_id":id,"plugin_id":plugin.manifest().id}),
    )
    .await
    .map_err(|_| AppError::DbTimeout)?;
    transaction
        .commit()
        .await
        .map_err(|_| AppError::DbTimeout)?;
    Ok(McpUserConnection {
        server_id: id,
        server_name: server.name,
        description: server.description,
        connected: true,
        connected_at: Some(Utc::now()),
        expires_at: request.expires_at,
        scopes: None,
    })
}

pub async fn sync_installed_plugin(
    state: &SharedState,
    id: Uuid,
    actor: Uuid,
) -> Result<Option<McpSyncResult>, AuthError> {
    let _guard = tokio::time::timeout(Duration::from_secs(5), CONFIG_LOCKS.lock(Uuid::nil(), id))
        .await
        .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?;
    let server = mcp_servers::Entity::find_by_id(id)
        .one(&state.database)
        .await
        .map_err(database_error)?
        .ok_or(AuthError::ResourceNotFound)?;
    let Some(plugin) = compile_plugin(
        &server.connection_config,
        server.transport_type,
        server.url.as_deref(),
    )
    .map_err(|_| AuthError::InvalidRequest {
        field: "connection_config.connector_plugin",
    })?
    else {
        return Ok(None);
    };
    let transaction = state.database.begin().await.map_err(database_error)?;
    let result = sync_tools(&transaction, &server, &plugin).await?;
    record_auth_event(
        &transaction,
        "mcp.plugin_tools_synced",
        Some(actor),
        serde_json::json!({"server_id":id}),
    )
    .await
    .map_err(|_| AuthError::DbTimeout)?;
    transaction.commit().await.map_err(database_error)?;
    Ok(Some(result))
}

fn database_error(error: sea_orm::DbErr) -> AuthError {
    eprintln!("MCP plugin persistence failed: {error}");
    AuthError::DbTimeout
}

const ENDPOINT_FIELDS: [(&str, &str); 4] = [
    ("/sse_url", "connection_config.sse_url"),
    ("/oauth/auth_url", "connection_config.oauth.auth_url"),
    ("/oauth/token_url", "connection_config.oauth.token_url"),
    (
        "/oauth/refresh_token_url",
        "connection_config.oauth.refresh_token_url",
    ),
];

// Self-hosted MCP servers may live on private networks or plain HTTP, but never on link-local or
// cloud-metadata addresses. Queries are allowed in MCP URLs, so they are stripped before checking.
fn endpoint_is_safe(raw: &str) -> bool {
    let Ok(mut url) = url::Url::parse(raw) else {
        return false;
    };
    url.set_query(None);
    connector_plugin::validate_endpoint_url(&url, true, true).is_ok()
}

// Every host a server's credentials can reach: the MCP endpoint, the OAuth endpoints that receive
// the client secret, and for a connector plugin each base URL its requests may use.
#[derive(Debug, PartialEq)]
struct CredentialDestination<'a> {
    url: Option<&'a str>,
    sse_url: Option<&'a Value>,
    oauth_token_url: Option<&'a Value>,
    oauth_refresh_token_url: Option<&'a Value>,
    plugin_base_url: Option<&'a str>,
    plugin_additional_base_urls: Option<&'a Value>,
    allow_insecure_http: bool,
    allow_private_network: bool,
}

impl<'a> CredentialDestination<'a> {
    fn of(server: &'a mcp_servers::Model) -> Self {
        let config = &server.connection_config;
        let plugin = config.get("connector_plugin");
        let flag = |name: &str| {
            plugin
                .and_then(|plugin| plugin.get(name))
                .and_then(Value::as_bool)
                .unwrap_or_default()
        };
        Self {
            url: server.url.as_deref(),
            sse_url: config.get("sse_url"),
            oauth_token_url: config.pointer("/oauth/token_url"),
            oauth_refresh_token_url: config.pointer("/oauth/refresh_token_url"),
            plugin_base_url: plugin.and_then(|plugin| {
                plugin
                    .get("base_url_override")
                    .and_then(Value::as_str)
                    .or_else(|| plugin.pointer("/manifest/base_url").and_then(Value::as_str))
            }),
            plugin_additional_base_urls: plugin
                .and_then(|plugin| plugin.pointer("/manifest/additional_base_urls")),
            allow_insecure_http: flag("allow_insecure_http"),
            allow_private_network: flag("allow_private_network"),
        }
    }
}

fn ensure_server_destination(server: &mcp_servers::Model, plugin: bool) -> Result<(), AuthError> {
    match server.transport_type {
        McpTransportType::Stdio => {
            let command = server
                .connection_config
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            crate::services::mcp_client::ensure_stdio_command_allowed(command).map_err(|error| {
                eprintln!("MCP stdio server rejected: {error}");
                AuthError::InvalidRequest {
                    field: "connection_config.command",
                }
            })
        }
        McpTransportType::Http | McpTransportType::Sse if !plugin => {
            if server
                .url
                .as_deref()
                .is_some_and(|url| !endpoint_is_safe(url))
            {
                return Err(AuthError::InvalidRequest { field: "url" });
            }
            for (pointer, field) in ENDPOINT_FIELDS {
                if let Some(value) = server.connection_config.pointer(pointer)
                    && !value.as_str().is_some_and(endpoint_is_safe)
                {
                    return Err(AuthError::InvalidRequest { field });
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOrigin {
    Admin(Uuid),
    StarterSeed,
}

impl SaveOrigin {
    fn actor(self) -> Option<Uuid> {
        match self {
            Self::Admin(user) => Some(user),
            Self::StarterSeed => None,
        }
    }
}

pub async fn save_server(
    state: &SharedState,
    mut model: mcp_servers::ActiveModel,
    create: bool,
    origin: SaveOrigin,
) -> Result<mcp_servers::Model, AuthError> {
    let actor = origin.actor();
    let id = model.clone().try_into_model().map_err(database_error)?.id;
    let client_secret_supplied = model.client_secret.is_set();
    let _guard = tokio::time::timeout(Duration::from_secs(5), CONFIG_LOCKS.lock(Uuid::nil(), id))
        .await
        .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?;
    if !create {
        let current = mcp_servers::Entity::find_by_id(id)
            .one(&state.database)
            .await
            .map_err(database_error)?
            .ok_or(AuthError::ResourceNotFound)?;
        let mut fresh: mcp_servers::ActiveModel = current.into();
        // Handler snapshots can precede another admin's commit; apply only explicitly changed fields.
        for column in mcp_servers::Column::iter() {
            let value = model.get(column);
            if value.is_set() {
                fresh.set(column, value.unwrap());
            }
        }
        model = fresh;
    }
    let preview = model.clone().try_into_model().map_err(database_error)?;
    crate::services::mcp_client::validate_transport_headers(&preview.connection_config).map_err(
        |_| AuthError::InvalidRequest {
            field: "connection_config.transport_config.headers",
        },
    )?;
    crate::services::mcp_client::tool_call_timeout(&preview.connection_config).map_err(|_| {
        AuthError::InvalidRequest {
            field: "connection_config.transport_config.tool_timeout_ms",
        }
    })?;
    let broker = crate::services::native_connector_broker::identity(&preview.connection_config)
        .map_err(|_| AuthError::InvalidRequest {
            field: "connection_config.oauth_broker",
        })?;
    if broker.is_some() {
        model.client_id = Set(None);
        model.client_secret = Set(None);
    }
    let plugin = compile_plugin(
        &preview.connection_config,
        preview.transport_type,
        preview.url.as_deref(),
    )
    .map_err(|error| {
        eprintln!("MCP plugin validation failed: {error}");
        AuthError::InvalidRequest {
            field: "connection_config.connector_plugin",
        }
    })?;
    if preview.enabled {
        ensure_server_destination(&preview, plugin.is_some())?;
    }
    if plugin
        .as_ref()
        .is_some_and(|plugin| plugin.manifest().auth == ConnectorAuth::Oauth2)
        && broker.is_none()
    {
        let client_id = preview
            .client_id
            .as_ref()
            .filter(|id| !id.trim().is_empty())
            .ok_or(AuthError::InvalidRequest { field: "client_id" })?;
        crate::services::mcp_client::oauth_config_from_connection(
            &preview.connection_config,
            client_id,
            preview.client_secret.clone(),
        )
        .map_err(|_| AuthError::InvalidRequest {
            field: "connection_config.oauth",
        })?;
    }
    if let Some(plugin) = &plugin {
        model.tool_count = Set(plugin.manifest().tools.len() as i32);
        model.last_synced_at = Set(Some(Utc::now()));
        model.status = Set(Some(
            if plugin.manifest().auth == ConnectorAuth::None {
                "connected"
            } else {
                "configured"
            }
            .into(),
        ));
    }
    let transaction = state.database.begin().await.map_err(database_error)?;
    let previous = if create {
        None
    } else {
        mcp_servers::Entity::find_by_id(preview.id)
            .lock_exclusive()
            .one(&transaction)
            .await
            .map_err(database_error)?
    };
    if plugin.is_some()
        && connectors::Entity::find()
            .filter(connectors::Column::ServerId.eq(preview.id))
            .one(&transaction)
            .await
            .map_err(database_error)?
            .is_some()
        && (broker.is_none()
            || previous.as_ref().is_none_or(|old| {
                old.connection_config != preview.connection_config || old.url != preview.url
            }))
    {
        return Err(AuthError::InvalidRequest {
            field: "connection_config.connector_plugin",
        });
    }
    // Stored user tokens and the OAuth client secret are not bound to a host, so any destination or
    // OAuth change drops the tokens, and the stored secret is never sent somewhere new.
    let destination_changed = previous
        .as_ref()
        .is_some_and(|old| CredentialDestination::of(old) != CredentialDestination::of(&preview));
    if destination_changed
        && !client_secret_supplied
        && broker.is_none()
        && preview.client_secret.is_some()
    {
        return Err(AuthError::InvalidRequest {
            field: "client_secret",
        });
    }
    let reset_credentials = destination_changed
        || previous.as_ref().is_some_and(|old| {
            old.transport_type != preview.transport_type
                || old.connection_config.get("oauth") != preview.connection_config.get("oauth")
                || old.client_id != preview.client_id
                || old.client_secret != preview.client_secret
                || old.connection_config.pointer("/connector_plugin/auth_mode")
                    != preview
                        .connection_config
                        .pointer("/connector_plugin/auth_mode")
                || old
                    .connection_config
                    .pointer("/connector_plugin/manifest/auth")
                    != preview
                        .connection_config
                        .pointer("/connector_plugin/manifest/auth")
                || old
                    .connection_config
                    .pointer("/connector_plugin/manifest/credential_delivery")
                    != preview
                        .connection_config
                        .pointer("/connector_plugin/manifest/credential_delivery")
                || old.connection_config.get("connector_plugin").is_some() != plugin.is_some()
        });
    let saved = if create {
        model.insert(&transaction).await
    } else {
        model.update(&transaction).await
    }
    .map_err(|error| {
        if matches!(
            error.sql_err(),
            Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
        ) {
            AuthError::McpServerNameConflict {
                name: Some(preview.name),
            }
        } else {
            database_error(error)
        }
    })?;
    if reset_credentials {
        mcp_connections::Entity::update_many()
            .col_expr(
                mcp_connections::Column::Connected,
                sea_orm::sea_query::Expr::value(false),
            )
            .col_expr(
                mcp_connections::Column::AccessToken,
                sea_orm::sea_query::Expr::value(None::<String>),
            )
            .col_expr(
                mcp_connections::Column::RefreshToken,
                sea_orm::sea_query::Expr::value(None::<String>),
            )
            .col_expr(
                mcp_connections::Column::ExpiresAt,
                sea_orm::sea_query::Expr::value(None::<chrono::DateTime<Utc>>),
            )
            .col_expr(
                mcp_connections::Column::ConnectedAt,
                sea_orm::sea_query::Expr::value(None::<chrono::DateTime<Utc>>),
            )
            .col_expr(
                mcp_connections::Column::Scopes,
                sea_orm::sea_query::Expr::value(None::<Value>),
            )
            .col_expr(
                mcp_connections::Column::TokenType,
                sea_orm::sea_query::Expr::value(None::<String>),
            )
            .col_expr(
                mcp_connections::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(mcp_connections::Column::ServerId.eq(saved.id))
            .exec(&transaction)
            .await
            .map_err(database_error)?;
        mcp_oauth_states::Entity::delete_many()
            .filter(mcp_oauth_states::Column::ServerId.eq(saved.id))
            .exec(&transaction)
            .await
            .map_err(database_error)?;
    }
    if let Some(plugin) = &plugin {
        sync_tools(&transaction, &saved, plugin).await?;
        // Completing a queued starter connector in this commit means a later admin removal is final.
        // A seed whose job is already gone (an admin installed the connector meanwhile) must not
        // commit, or it could bring back a connector the admin has since removed.
        let completed =
            pending_starter_connectors::Entity::delete_by_id(plugin.manifest().id.clone())
                .exec(&transaction)
                .await
                .map_err(database_error)?
                .rows_affected;
        if origin == SaveOrigin::StarterSeed && completed == 0 {
            return Err(AuthError::DbConflict);
        }
        record_auth_event(&transaction, "mcp.plugin_saved", actor, serde_json::json!({
            "server_id": saved.id, "plugin_id": plugin.manifest().id, "plugin_version": plugin.manifest().version,
        })).await.map_err(|_| AuthError::DbTimeout)?;
    } else if previous
        .as_ref()
        .is_some_and(|old| old.connection_config.get("connector_plugin").is_some())
    {
        remove_tools(&transaction, saved.id).await?;
        record_auth_event(
            &transaction,
            "mcp.plugin_removed",
            actor,
            serde_json::json!({"server_id":saved.id}),
        )
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    }
    transaction.commit().await.map_err(database_error)?;
    state.upsert_mcp_client(&saved).await;
    Ok(saved)
}

async fn sync_tools<C: sea_orm::ConnectionTrait>(
    database: &C,
    server: &mcp_servers::Model,
    plugin: &CompiledConnector,
) -> Result<McpSyncResult, AuthError> {
    let existing = mcp_tools::Entity::find()
        .filter(mcp_tools::Column::ServerId.eq(server.id))
        .all(database)
        .await
        .map_err(database_error)?;
    let mut existing: HashMap<_, _> = existing
        .into_iter()
        .map(|tool| (tool.original_name.clone(), tool))
        .collect();
    let mut added = 0;
    let mut updated = 0;
    for tool in &plugin.manifest().tools {
        let old = existing.remove(&tool.name);
        let is_new = old.is_none();
        let mut model: mcp_tools::ActiveModel = if let Some(old) = old {
            updated += 1;
            old.into()
        } else {
            added += 1;
            mcp_tools::ActiveModel {
                id: Set(Uuid::new_v4()),
                server_id: Set(server.id),
                enabled: Set(true),
                original_name: Set(tool.name.clone()),
                inherit_access_from_server: Set(true),
                created_at: Set(Utc::now()),
                ..Default::default()
            }
        };
        model.server_name = Set(server.name.clone());
        model.name = Set(sanitize_tool_name(&tool.name));
        model.description = Set(Some(tool.description.clone()));
        model.input_schema = Set(tool.input_schema.clone());
        model.parameters = Set(tool.input_schema.clone());
        model.is_read_only = Set(tool.read_only);
        model.destructive_hint = Set(Some(tool.destructive));
        model.last_synced_at = Set(Some(Utc::now()));
        model.updated_at = Set(Utc::now());
        if is_new {
            model.insert(database).await.map_err(database_error)?;
        } else {
            model.update(database).await.map_err(database_error)?;
        }
    }
    let removed = existing.len() as i32;
    if !existing.is_empty() {
        remove_tool_ids(
            database,
            existing.into_values().map(|tool| tool.id).collect(),
        )
        .await?;
    }
    Ok(McpSyncResult {
        success: true,
        tools_added: Some(added),
        tools_updated: Some(updated),
        tools_removed: Some(removed),
        total_tools: Some(plugin.manifest().tools.len() as i32),
        synced_at: Some(Utc::now()),
        error: None,
    })
}

async fn remove_tool_ids<C: sea_orm::ConnectionTrait>(
    database: &C,
    ids: Vec<Uuid>,
) -> Result<(), AuthError> {
    if ids.is_empty() {
        return Ok(());
    }
    mcp_access_policies::Entity::delete_many()
        .filter(mcp_access_policies::Column::ToolId.is_in(ids.clone()))
        .exec(database)
        .await
        .map_err(database_error)?;
    mcp_server_tools::Entity::delete_many()
        .filter(mcp_server_tools::Column::ToolId.is_in(ids.clone()))
        .exec(database)
        .await
        .map_err(database_error)?;
    mcp_tools::Entity::delete_many()
        .filter(mcp_tools::Column::Id.is_in(ids))
        .exec(database)
        .await
        .map_err(database_error)?;
    Ok(())
}

async fn remove_tools<C: sea_orm::ConnectionTrait>(
    database: &C,
    server: Uuid,
) -> Result<(), AuthError> {
    let tools = mcp_tools::Entity::find()
        .filter(mcp_tools::Column::ServerId.eq(server))
        .all(database)
        .await
        .map_err(database_error)?;
    remove_tool_ids(database, tools.into_iter().map(|tool| tool.id).collect()).await
}

pub async fn delete_server(state: &SharedState, id: Uuid, actor: Uuid) -> Result<(), AuthError> {
    let _guard = tokio::time::timeout(Duration::from_secs(5), CONFIG_LOCKS.lock(Uuid::nil(), id))
        .await
        .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?;
    let transaction = state.database.begin().await.map_err(database_error)?;
    let previous = mcp_servers::Entity::find_by_id(id)
        .lock_exclusive()
        .one(&transaction)
        .await
        .map_err(database_error)?;
    if previous
        .as_ref()
        .is_some_and(|server| server.connection_config.get("connector_plugin").is_some())
    {
        remove_tools(&transaction, id).await?;
        mcp_access_policies::Entity::delete_many()
            .filter(mcp_access_policies::Column::ServerId.eq(id))
            .exec(&transaction)
            .await
            .map_err(database_error)?;
        mcp_connections::Entity::delete_many()
            .filter(mcp_connections::Column::ServerId.eq(id))
            .exec(&transaction)
            .await
            .map_err(database_error)?;
        mcp_oauth_states::Entity::delete_many()
            .filter(mcp_oauth_states::Column::ServerId.eq(id))
            .exec(&transaction)
            .await
            .map_err(database_error)?;
        project_mcp_servers::Entity::delete_many()
            .filter(project_mcp_servers::Column::ServerId.eq(id))
            .exec(&transaction)
            .await
            .map_err(database_error)?;
        record_auth_event(
            &transaction,
            "mcp.plugin_deleted",
            Some(actor),
            serde_json::json!({"server_id":id}),
        )
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    }
    crate::services::connectors_helpers::release_server_connections(&transaction, id)
        .await
        .map_err(|_| AuthError::DbTimeout)?;
    mcp_servers::Entity::delete_by_id(id)
        .exec(&transaction)
        .await
        .map_err(database_error)?;
    transaction.commit().await.map_err(database_error)?;
    state.remove_mcp_client(&id).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::mcp_servers::McpTransportType;
    use crate::services::mcp_client::McpServerClient;
    use serde_json::json;

    fn config(base: &str, auth: &str) -> Value {
        let mut manifest: Value =
            serde_json::from_str(include_str!("../../connector-plugin/example.json")).unwrap();
        manifest["base_url"] = json!(base);
        manifest["auth"] = json!(auth);
        let mut config = json!({"connector_plugin":{"manifest":manifest}});
        if auth == "oauth2" {
            config["oauth"] = json!({"auth_url":"https://login.microsoftonline.com/organizations/oauth2/v2.0/authorize","token_url":"https://login.microsoftonline.com/organizations/oauth2/v2.0/token","redirect_url":"http://localhost:5173/mcp/oauth/callback","scopes":["Mail.Read"]});
        }
        config
    }

    #[test]
    fn existing_mcp_servers_are_not_reinterpreted_as_plugins() {
        assert!(
            compile_plugin(&json!({"command":"db-mcp"}), McpTransportType::Stdio, None)
                .unwrap()
                .is_none()
        );
        assert!(
            compile_plugin(
                &json!({"oauth":{}}),
                McpTransportType::Http,
                Some("https://example.com/mcp")
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn rejects_mixed_or_inconsistent_plugin_configuration() {
        let base = "https://graph.microsoft.com/v1.0";
        let value = config(base, "oauth2");
        assert!(compile_plugin(&value, McpTransportType::Stdio, Some(base)).is_err());
        assert!(
            compile_plugin(&value, McpTransportType::Http, Some("https://example.com")).is_err()
        );
        assert!(compile_plugin(&value, McpTransportType::Http, None).is_err());
        for key in [
            "grengin_connector_key",
            "command",
            "transport_config",
            "db_url",
        ] {
            let mut value = value.clone();
            value[key] = json!("not-allowed");
            assert!(
                compile_plugin(&value, McpTransportType::Http, Some(base)).is_err(),
                "{key}"
            );
        }
        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove("oauth");
        assert!(compile_plugin(&missing, McpTransportType::Http, Some(base)).is_err());
        let mut public = config(base, "none");
        public["oauth"] = json!({});
        assert!(compile_plugin(&public, McpTransportType::Http, Some(base)).is_err());
    }

    #[test]
    fn rejects_incomplete_or_unsafe_oauth_metadata() {
        let base = "https://graph.microsoft.com/v1.0";
        for (field, value) in [
            ("auth_url", json!("http://example.com/authorize")),
            ("token_url", json!("https://169.254.169.254/token")),
            ("redirect_url", json!("http://evil.example/callback")),
            (
                "redirect_url",
                json!("https://user:password@example.com/callback"),
            ),
            (
                "redirect_url",
                json!("https://example.com/callback#fragment"),
            ),
            ("scopes", json!(["bad scope"])),
            ("scopes", json!(["Mail.Read Files.Read"])),
        ] {
            let mut value_config = config(base, "oauth2");
            value_config["oauth"][field] = value;
            assert!(
                compile_plugin(&value_config, McpTransportType::Http, Some(base)).is_err(),
                "{field}"
            );
        }
        let mut value = config(base, "oauth2");
        value["oauth"] = json!({});
        assert!(compile_plugin(&value, McpTransportType::Http, Some(base)).is_err());
    }

    #[test]
    fn tools_preserve_input_schema_and_read_write_annotations() {
        let base = "https://graph.microsoft.com/v1.0";
        let plugin = compile_plugin(&config(base, "oauth2"), McpTransportType::Http, Some(base))
            .unwrap()
            .unwrap();
        let tools = plugin_tools(&plugin);
        assert_eq!(tools.len(), 4);
        assert_eq!(
            tools[0].annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );
        assert_eq!(
            tools[3].annotations.as_ref().unwrap().read_only_hint,
            Some(false)
        );
        assert!(tools[1].input_schema.contains_key("required"));
    }

    #[tokio::test]
    async fn installed_plugin_metadata_is_listed_locally_without_oauth_or_network() {
        let base = "https://graph.microsoft.com/v1.0";
        let client = McpServerClient::new(
            Uuid::new_v4(),
            "Plugin".into(),
            McpTransportType::Http,
            Some(base.into()),
            config(base, "oauth2"),
            None,
        );
        assert_eq!(client.list_tools().await.unwrap().len(), 4);
        let error = client
            .call_tool("list_mail", json!({}), None, Some(Uuid::new_v4()), None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("authentication required"));
    }

    #[tokio::test]
    async fn invalid_persisted_plugin_fails_closed_without_mcp_fallback() {
        let base = "http://127.0.0.1:1";
        let client = McpServerClient::new(
            Uuid::new_v4(),
            "Invalid".into(),
            McpTransportType::Http,
            Some(base.into()),
            json!({"connector_plugin":null}),
            None,
        );
        assert!(
            client
                .list_tools()
                .await
                .unwrap_err()
                .to_string()
                .contains("config")
        );
        assert!(
            client
                .call_tool(
                    "anything",
                    json!({}),
                    Some("token".into()),
                    Some(Uuid::new_v4()),
                    None,
                )
                .await
                .is_err()
        );
    }

    #[test]
    fn every_host_a_plugin_can_reach_is_part_of_its_credential_destination() {
        let server = |connection_config: Value| mcp_servers::Model {
            id: Uuid::nil(),
            name: "Jira".into(),
            description: None,
            icon: None,
            transport_type: McpTransportType::Http,
            connection_config,
            client_id: None,
            client_secret: None,
            url: None,
            enabled: true,
            status: None,
            status_message: None,
            tool_count: 0,
            default_access: crate::models::mcp_servers::McpDefaultAccess::AllUsers,
            last_connected_at: None,
            last_synced_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let original = server(config("https://graph.microsoft.com/v1.0", "oauth2"));
        let same = CredentialDestination::of(&original);
        let mut edited = original.clone();
        edited.connection_config["connector_plugin"]["configuration"] = json!({"cloud_id": "abc"});
        edited.connection_config["connector_plugin"]["manifest"]["name"] = json!("Renamed");
        assert_eq!(CredentialDestination::of(&edited), same);
        edited.connection_config["connector_plugin"]["allow_private_network"] = json!(false);
        assert_eq!(CredentialDestination::of(&edited), same);
        for change in [
            json!({"base_url_override": "https://attacker.example/v1.0"}),
            json!({"allow_private_network": true}),
            json!({"allow_insecure_http": true}),
        ] {
            let mut moved = original.clone();
            for (key, value) in change.as_object().unwrap() {
                moved.connection_config["connector_plugin"][key] = value.clone();
            }
            assert_ne!(CredentialDestination::of(&moved), same, "{change}");
        }
        let mut moved = original.clone();
        moved.connection_config["connector_plugin"]["manifest"]["base_url"] =
            json!("https://attacker.example/v1.0");
        assert_ne!(CredentialDestination::of(&moved), same);
        let mut moved = original.clone();
        moved.connection_config["connector_plugin"]["manifest"]["additional_base_urls"] =
            json!({"files": "https://attacker.example/"});
        assert_ne!(CredentialDestination::of(&moved), same);
        let mut moved = original.clone();
        moved.connection_config["oauth"]["token_url"] = json!("https://attacker.example/token");
        assert_ne!(CredentialDestination::of(&moved), same);
        let mut callback = original.clone();
        callback.connection_config["oauth"]["redirect_url"] = json!("https://app.example/callback");
        callback.connection_config["oauth"]["scopes"] = json!(["Mail.Read", "Mail.Send"]);
        assert_eq!(CredentialDestination::of(&callback), same);
    }
}
