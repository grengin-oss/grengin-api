// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use axum::response::Response;
use chrono::{Duration, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QuerySelect, Set, TransactionTrait,
};
use serde::Serialize;
use std::collections::HashMap;
use uuid::Uuid;

use crate::{
    auth::encryption::{decrypt_key, encrypt_key},
    dto::mcp::{McpAccessRule, McpOauthCallbackQuery, McpServer, McpTool, McpToolExecution},
    error::AppError,
    models::{
        departments, mcp_access_policies, mcp_connections, mcp_executions, mcp_oauth_states,
        mcp_servers, mcp_servers::McpTransportType, mcp_tools, roles, users,
    },
    services::mcp_tools::mcp_server_short_id,
    services::{
        connector_tokens::IssuedToken,
        mcp_client::{
            McpClientError, McpOAuthConfig, McpOAuthTokens, build_authorization_url, exchange_code,
            oauth_config_from_connection, refresh_token,
        },
        mcp_oauth::{
            OAuthStateRejection, StoredToken, allowed_redirect_uri, check_oauth_state, seal_token,
        },
        mcp_service::build_oauth_callback_response,
        mcp_tools::{McpServerSummary, McpToolDescriptor, usable_server_ids},
    },
    state::SharedState,
};

pub fn encrypt_db_url_in_config(
    app_key: &[u8; 32],
    connection_config: &mut serde_json::Value,
) -> Result<(), AppError> {
    let Some(obj) = connection_config.as_object_mut() else {
        return Ok(());
    };
    let Some(db_url_value) = obj.get("db_url").cloned() else {
        return Ok(());
    };
    let Some(db_url) = db_url_value.as_str() else {
        return Ok(());
    };
    if decrypt_key(app_key, db_url).is_ok() {
        return Ok(());
    }
    let encrypted = encrypt_key(app_key, db_url.as_bytes())
        .map_err(|_| AppError::ServiceTemporarilyUnavailable)?;
    obj.insert("db_url".to_string(), serde_json::Value::String(encrypted));
    Ok(())
}

// The web app fills the secret field with the preview and sends it back when anything else is
// saved, which would replace the real secret with its preview.
pub fn is_secret_preview(state: &SharedState, stored: &Option<String>, submitted: &str) -> bool {
    state.get_decrypted_api_key_preview(stored).as_deref() == Some(submitted)
}

pub fn to_server_dto(state: &SharedState, model: mcp_servers::Model, connected: bool) -> McpServer {
    McpServer {
        id: model.id,
        name: model.name,
        description: model.description,
        icon: model.icon,
        transport_type: model.transport_type,
        connection_config: model.connection_config,
        client_id: model.client_id,
        client_secret_configured: model.client_secret.is_some(),
        client_secret_preview: state.get_decrypted_api_key_preview(&model.client_secret),
        url: model.url,
        enabled: model.enabled,
        status: model.status,
        status_message: model.status_message,
        tool_count: model.tool_count,
        default_access: model.default_access,
        connected,
        last_connected_at: model.last_connected_at,
        last_synced_at: model.last_synced_at,
        created_at: model.created_at,
        updated_at: model.updated_at,
    }
}

pub fn set_tool_details(model: &mut mcp_tools::ActiveModel, tool: &rmcp::model::Tool) {
    let annotations = tool.annotations.as_ref();
    model.title = Set(tool
        .title
        .clone()
        .or_else(|| annotations.and_then(|a| a.title.clone()))
        .filter(|title| !title.trim().is_empty()));
    model.is_read_only = Set(annotations.and_then(|a| a.read_only_hint).unwrap_or(false));
    model.destructive_hint = Set(annotations.and_then(|a| a.destructive_hint));
    model.idempotent_hint = Set(annotations.and_then(|a| a.idempotent_hint));
    model.open_world_hint = Set(annotations.and_then(|a| a.open_world_hint));
    model.output_schema = Set(tool
        .output_schema
        .as_ref()
        .and_then(|schema| serde_json::to_value(schema.as_ref()).ok()));
}

pub fn to_tool_dto(model: &mcp_tools::Model) -> McpTool {
    McpTool {
        id: model.id,
        server_id: model.server_id,
        server_name: model.server_name.clone(),
        name: model.name.clone(),
        original_name: model.original_name.clone(),
        description: model.description.clone(),
        input_schema: model.input_schema.clone(),
        parameters: model.parameters.clone(),
        enabled: model.enabled,
        is_read_only: model.is_read_only,
        inherit_access_from_server: model.inherit_access_from_server,
        last_synced_at: model.last_synced_at,
    }
}

// What people ask a connector for and what it answers is chat content, so nobody else sees it.
pub fn to_execution_dto(model: mcp_executions::Model) -> McpToolExecution {
    McpToolExecution {
        id: model.id,
        server_id: model.server_id,
        server_name: model.server_name,
        tool_name: model.tool_name,
        conversation_id: model.conversation_id,
        user_id: model.user_id,
        user_email: model.user_email,
        is_error: model.is_error,
        duration_ms: model.duration_ms,
        executed_at: model.executed_at,
    }
}

pub fn to_access_rule_dto(model: mcp_access_policies::Model) -> McpAccessRule {
    let priority = match model.access_type {
        mcp_access_policies::McpAccessType::User => 300,
        mcp_access_policies::McpAccessType::Department => 200,
        mcp_access_policies::McpAccessType::Role => 100,
    };
    McpAccessRule {
        id: Some(model.id),
        access_type: model.access_type,
        role_id: model.role_id,
        role_name: model.role_name,
        department_id: model.department_id,
        department_name: None,
        user_id: model.user_id,
        user_email: None,
        permission: model.permission,
        inherit_departments: model.inherit_departments,
        priority,
    }
}

pub async fn build_access_rule_dtos(
    db: &DatabaseConnection,
    rules: Vec<mcp_access_policies::Model>,
) -> Result<Vec<McpAccessRule>, AppError> {
    let user_ids: Vec<Uuid> = rules.iter().filter_map(|rule| rule.user_id).collect();
    let department_ids: Vec<Uuid> = rules.iter().filter_map(|rule| rule.department_id).collect();
    let role_ids: Vec<Uuid> = rules.iter().filter_map(|rule| rule.role_id).collect();

    let mut user_email_map: HashMap<Uuid, String> = HashMap::new();
    if !user_ids.is_empty() {
        let rows = users::Entity::find()
            .select_only()
            .column(users::Column::Id)
            .column(users::Column::Email)
            .filter(users::Column::Id.is_in(user_ids))
            .into_tuple::<(Uuid, String)>()
            .all(db)
            .await
            .map_err(|e| {
                eprintln!("user lookup error: {e}");
                AppError::DbTimeout
            })?;
        for (id, email) in rows {
            user_email_map.insert(id, email);
        }
    }

    let mut department_name_map: HashMap<Uuid, String> = HashMap::new();
    if !department_ids.is_empty() {
        let rows = departments::Entity::find()
            .select_only()
            .column(departments::Column::Id)
            .column(departments::Column::Name)
            .filter(departments::Column::Id.is_in(department_ids))
            .into_tuple::<(Uuid, String)>()
            .all(db)
            .await
            .map_err(|e| {
                eprintln!("department lookup error: {e}");
                AppError::DbTimeout
            })?;
        for (id, name) in rows {
            department_name_map.insert(id, name);
        }
    }

    let mut role_name_map: HashMap<Uuid, String> = HashMap::new();
    if !role_ids.is_empty() {
        let rows = roles::Entity::find()
            .select_only()
            .column(roles::Column::Id)
            .column(roles::Column::Name)
            .filter(roles::Column::Id.is_in(role_ids))
            .into_tuple::<(Uuid, String)>()
            .all(db)
            .await
            .map_err(|e| {
                eprintln!("role lookup error: {e}");
                AppError::DbTimeout
            })?;
        for (id, name) in rows {
            role_name_map.insert(id, name);
        }
    }

    let dtos = rules
        .into_iter()
        .map(|rule| {
            let user_id = rule.user_id;
            let department_id = rule.department_id;
            let role_id = rule.role_id;
            let mut dto = to_access_rule_dto(rule);
            dto.user_email = user_id.and_then(|id| user_email_map.get(&id).cloned());
            dto.department_name =
                department_id.and_then(|id| department_name_map.get(&id).cloned());
            dto.role_name = role_id
                .and_then(|id| role_name_map.get(&id).cloned())
                .or(dto.role_name);
            dto
        })
        .collect();

    Ok(dtos)
}

pub async fn upsert_connection(
    state: &SharedState,
    user_id: Uuid,
    server_id: Uuid,
    connected: bool,
) -> Result<(), AppError> {
    let txn = state
        .database
        .begin()
        .await
        .map_err(|_| AppError::DbUnavailable)?;
    upsert_connection_with(&txn, user_id, server_id, connected).await?;
    txn.commit().await.map_err(|_| AppError::DbTimeout)?;
    if !connected {
        let client = state.mcp_clients.read().await.get(&server_id).cloned();
        if let Some(client) = client {
            client.invalidate_user_session(user_id).await;
        }
    }
    Ok(())
}

async fn upsert_connection_with<C: ConnectionTrait>(
    db: &C,
    user_id: Uuid,
    server_id: Uuid,
    connected: bool,
) -> Result<(), AppError> {
    if !connected {
        // A disconnect also withdraws sign-ins still in flight; otherwise their late
        // callback would redeem the state and reconnect the account.
        mcp_oauth_states::Entity::delete_many()
            .filter(mcp_oauth_states::Column::UserId.eq(user_id))
            .filter(mcp_oauth_states::Column::ServerId.eq(server_id))
            .exec(db)
            .await
            .map_err(|_| AppError::DbTimeout)?;
        crate::services::connector_chat_tools::clear_chat_preference(db, user_id, server_id)
            .await?;
    }
    if let Some(existing) = mcp_connections::Entity::find()
        .filter(mcp_connections::Column::UserId.eq(user_id))
        .filter(mcp_connections::Column::ServerId.eq(server_id))
        .one(db)
        .await
        .map_err(|_| AppError::DbUnavailable)?
    {
        let mut active: mcp_connections::ActiveModel = existing.into();
        active.connected = Set(connected);
        if connected {
            active.connected_at = Set(Some(Utc::now()));
        } else {
            active.connected_at = Set(None);
            active.expires_at = Set(None);
            active.scopes = Set(None);
            active.access_token = Set(None);
            active.refresh_token = Set(None);
            active.token_type = Set(None);
        }
        active.updated_at = Set(Utc::now());
        active.update(db).await.map_err(|e| {
            eprintln!("Db update error {}", e);
            AppError::DbTimeout
        })?;
    } else {
        let model = mcp_connections::ActiveModel {
            id: Set(Uuid::new_v4()),
            user_id: Set(user_id),
            server_id: Set(server_id),
            server_name: Set("".into()),
            connected: Set(connected),
            connected_at: Set(if connected { Some(Utc::now()) } else { None }),
            expires_at: Set(None),
            scopes: Set(None),
            access_token: Set(None),
            refresh_token: Set(None),
            token_type: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
        };
        model.insert(db).await.map_err(|e| {
            eprintln!("Db insert error {}", e);
            AppError::DbTimeout
        })?;
    }
    Ok(())
}

pub async fn resolve_mcp_oauth_token(
    state: &SharedState,
    user_id: Uuid,
    server_id: Uuid,
    client_url: Option<&str>,
) -> Result<Option<String>, AppError> {
    Ok(resolve_issued_token(state, user_id, server_id, client_url)
        .await?
        .map(|issued| issued.secret))
}

pub async fn resolve_issued_token(
    state: &SharedState,
    user_id: Uuid,
    server_id: Uuid,
    client_url: Option<&str>,
) -> Result<Option<IssuedToken>, AppError> {
    if let Some(token) = crate::services::connectors_helpers::resolve_mcp_connection_token(
        state, user_id, server_id, client_url,
    )
    .await?
    {
        return Ok(token);
    }
    // One provider refresh per connection in this single-instance deployment. Waiting callers
    // re-read the saved tokens instead of redeeming the same rotating refresh token twice.
    let _refresh_lock = state.mcp_refresh_locks.lock(user_id, server_id).await;
    let connection = mcp_connections::Entity::find()
        .filter(mcp_connections::Column::UserId.eq(user_id))
        .filter(mcp_connections::Column::ServerId.eq(server_id))
        .one(&state.database)
        .await
        .map_err(|e| {
            eprintln!("mcp connection lookup error: {e}");
            AppError::DbTimeout
        })?;

    let Some(connection) = connection else {
        return Ok(None);
    };
    if !connection.connected {
        return Ok(None);
    }

    let app_key = &state.settings.auth.app_key;
    let Some(access_token) = open_stored_token(app_key, connection.access_token.as_deref()) else {
        return Ok(None);
    };
    let refresh_token_value = open_stored_token(app_key, connection.refresh_token.as_deref());

    let needs_refresh = connection.expires_at.is_some_and(|exp| exp <= Utc::now());
    if !needs_refresh {
        if (access_token.needs_sealing()
            || refresh_token_value
                .as_ref()
                .is_some_and(StoredToken::needs_sealing))
            && let Err(e) = seal_legacy_tokens(
                state,
                connection,
                &access_token,
                refresh_token_value.as_ref(),
            )
            .await
        {
            eprintln!("mcp oauth legacy token sealing error: {e:?}");
        }
        return Ok(Some(IssuedToken::direct(access_token.secret())));
    }

    let Some(refresh_token_value) = refresh_token_value else {
        return Ok(None);
    };

    let server = mcp_servers::Entity::find_by_id(server_id)
        .one(&state.database)
        .await
        .map_err(|e| {
            eprintln!("mcp server lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    let oauth_config = build_oauth_config(&state, &server)?;
    let refreshed = match refresh_token(
        &oauth_config,
        refresh_token_value.secret(),
        server_token_client(&server, &oauth_config)?,
    )
    .await
    {
        Ok(refreshed) => refreshed,
        Err(McpClientError::OAuthGrantRejected) => {
            if forget_rejected_tokens(&state.database, &connection, false).await? {
                return Ok(None);
            }
            // A reconnect replaced the refused sign-in meanwhile; the next call uses the new one.
            return Err(AppError::ServiceTemporarilyUnavailable);
        }
        Err(e) => {
            eprintln!("mcp oauth refresh error: {e}");
            return Err(AppError::ServiceTemporarilyUnavailable);
        }
    };

    let refreshed = retain_refresh_token(refreshed, refresh_token_value.secret());
    let refreshed_access_token = refreshed.access_token.clone();
    let saved =
        store_refreshed_oauth_tokens(&state.database, app_key, &connection, refreshed).await?;
    Ok(saved.then(|| IssuedToken::direct(&refreshed_access_token)))
}

// The connection stays connected without a usable token, which reads as needs-reconnect. Keeping
// the refresh token only expires the access token, so the next call renews it. Applies only to
// the sign-in that failed: a reconnect or disconnect since it was read changes updatedAt.
async fn forget_rejected_tokens<C: ConnectionTrait>(
    db: &C,
    expected: &mcp_connections::Model,
    keep_refresh_token: bool,
) -> Result<bool, AppError> {
    let mut active = mcp_connections::ActiveModel {
        expires_at: Set(keep_refresh_token.then(Utc::now)),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    if !keep_refresh_token {
        active.access_token = Set(None);
        active.refresh_token = Set(None);
    }
    let updated = mcp_connections::Entity::update_many()
        .set(active)
        .filter(mcp_connections::Column::Id.eq(expected.id))
        .filter(mcp_connections::Column::Connected.eq(true))
        .filter(mcp_connections::Column::UpdatedAt.eq(expected.updated_at))
        .exec(db)
        .await
        .map_err(|e| {
            eprintln!("mcp oauth rejected token update error: {e}");
            AppError::DbTimeout
        })?;
    Ok(updated.rows_affected == 1)
}

pub async fn forget_rejected_access_token(
    state: &SharedState,
    user_id: Uuid,
    server_id: Uuid,
    rejected: &str,
) -> Result<(), AppError> {
    let _refresh_lock = state.mcp_refresh_locks.lock(user_id, server_id).await;
    let Some(connection) = mcp_connections::Entity::find()
        .filter(mcp_connections::Column::UserId.eq(user_id))
        .filter(mcp_connections::Column::ServerId.eq(server_id))
        .filter(mcp_connections::Column::Connected.eq(true))
        .one(&state.database)
        .await
        .map_err(|e| {
            eprintln!("mcp connection lookup error: {e}");
            AppError::DbTimeout
        })?
    else {
        return Ok(());
    };
    let app_key = &state.settings.auth.app_key;
    // A token renewed or replaced since the call started is not the one the provider refused.
    if open_stored_token(app_key, connection.access_token.as_deref())
        .is_none_or(|current| current.secret() != rejected)
    {
        return Ok(());
    }
    let can_refresh = open_stored_token(app_key, connection.refresh_token.as_deref()).is_some();
    forget_rejected_tokens(&state.database, &connection, can_refresh).await?;
    Ok(())
}

fn retain_refresh_token(mut tokens: McpOAuthTokens, previous: &str) -> McpOAuthTokens {
    // OAuth refresh responses may omit refresh_token when the current one stays valid.
    // Do not apply this fallback to a fresh authorization, which may be a different account.
    if tokens.refresh_token.is_none() {
        tokens.refresh_token = Some(previous.to_string());
    }
    tokens
}

fn open_stored_token(app_key: &[u8; 32], stored: Option<&str>) -> Option<StoredToken> {
    StoredToken::open(app_key, stored?)
        .inspect_err(|e| eprintln!("mcp oauth token decryption error: {e:?}"))
        .ok()
}

async fn seal_legacy_tokens(
    state: &SharedState,
    connection: mcp_connections::Model,
    access_token: &StoredToken,
    refresh_token: Option<&StoredToken>,
) -> Result<(), AppError> {
    let app_key = &state.settings.auth.app_key;
    let sealed_refresh_token = refresh_token
        .map(|token| seal_token(app_key, token.secret()))
        .transpose()?;
    let active = mcp_connections::ActiveModel {
        access_token: Set(Some(seal_token(app_key, access_token.secret())?)),
        refresh_token: Set(sealed_refresh_token),
        ..Default::default()
    };
    mcp_connections::Entity::update_many()
        .set(active)
        .filter(mcp_connections::Column::Id.eq(connection.id))
        .filter(mcp_connections::Column::Connected.eq(true))
        .filter(mcp_connections::Column::UpdatedAt.eq(connection.updated_at))
        .exec(&state.database)
        .await
        .map_err(|e| {
            eprintln!("mcp connection update error: {e}");
            AppError::DbTimeout
        })?;
    Ok(())
}

async fn store_refreshed_oauth_tokens<C: ConnectionTrait>(
    db: &C,
    app_key: &[u8; 32],
    expected: &mcp_connections::Model,
    tokens: McpOAuthTokens,
) -> Result<bool, AppError> {
    let mut active = mcp_connections::ActiveModel {
        access_token: Set(Some(seal_token(app_key, &tokens.access_token)?)),
        refresh_token: Set(tokens
            .refresh_token
            .as_deref()
            .map(|token| seal_token(app_key, token))
            .transpose()?),
        expires_at: Set(tokens.expires_at),
        updated_at: Set(Utc::now()),
        ..Default::default()
    };
    if !tokens.scopes.is_empty() {
        active.scopes = Set(Some(serde_json::json!(tokens.scopes)));
    }
    if let Some(token_type) = tokens.token_type {
        active.token_type = Set(Some(token_type));
    }
    // A disconnect or a new authorization while the provider was responding invalidates
    // this refresh. Never recreate/reconnect that row or return its obsolete access token.
    let updated = mcp_connections::Entity::update_many()
        .set(active)
        .filter(mcp_connections::Column::Id.eq(expected.id))
        .filter(mcp_connections::Column::Connected.eq(true))
        .filter(mcp_connections::Column::UpdatedAt.eq(expected.updated_at))
        .exec(db)
        .await
        .map_err(|error| {
            eprintln!("mcp oauth refresh store failed: {error}");
            AppError::DbTimeout
        })?;
    Ok(updated.rows_affected == 1)
}

pub(crate) async fn store_oauth_tokens_with<C: ConnectionTrait>(
    db: &C,
    app_key: &[u8; 32],
    user_id: Uuid,
    server_id: Uuid,
    server_name: &str,
    tokens: McpOAuthTokens,
) -> Result<(), AppError> {
    let now = Utc::now();
    let access_token = seal_token(app_key, &tokens.access_token)?;
    let refresh_token = tokens
        .refresh_token
        .as_deref()
        .map(|token| seal_token(app_key, token))
        .transpose()?;
    let scopes_json = if tokens.scopes.is_empty() {
        None
    } else {
        Some(serde_json::to_value(tokens.scopes.clone()).map_err(|e| {
            eprintln!("mcp oauth scopes serialize error: {e}");
            AppError::DbTimeout
        })?)
    };

    if let Some(existing) = mcp_connections::Entity::find()
        .filter(mcp_connections::Column::UserId.eq(user_id))
        .filter(mcp_connections::Column::ServerId.eq(server_id))
        .one(db)
        .await
        .map_err(|e| {
            eprintln!("mcp connection lookup error: {e}");
            AppError::DbTimeout
        })?
    {
        let mut active: mcp_connections::ActiveModel = existing.into();
        active.connected = Set(true);
        active.connected_at = Set(Some(now));
        active.expires_at = Set(tokens.expires_at);
        active.scopes = Set(scopes_json);
        active.access_token = Set(Some(access_token));
        active.refresh_token = Set(refresh_token);
        active.token_type = Set(tokens.token_type);
        active.updated_at = Set(now);
        active.update(db).await.map_err(|e| {
            eprintln!("mcp connection update error: {e}");
            AppError::DbTimeout
        })?;
        return Ok(());
    }

    let model = mcp_connections::ActiveModel {
        id: Set(Uuid::new_v4()),
        user_id: Set(user_id),
        server_id: Set(server_id),
        server_name: Set(server_name.to_string()),
        connected: Set(true),
        connected_at: Set(Some(now)),
        expires_at: Set(tokens.expires_at),
        scopes: Set(scopes_json),
        access_token: Set(Some(access_token)),
        refresh_token: Set(refresh_token),
        token_type: Set(tokens.token_type),
        created_at: Set(now),
        updated_at: Set(now),
    };
    model.insert(db).await.map_err(|e| {
        eprintln!("mcp connection insert error: {e}");
        AppError::DbTimeout
    })?;
    Ok(())
}

fn server_token_client(
    server: &mcp_servers::Model,
    config: &McpOAuthConfig,
) -> Result<&'static reqwest::Client, AppError> {
    let allow_private = server
        .connection_config
        .get("connector_plugin")
        .is_none_or(|plugin| plugin["allow_private_network"] == true);
    crate::services::safe_egress::oauth_token_client(
        std::iter::once(config.token_url.as_str()).chain(config.refresh_token_url.as_deref()),
        allow_private,
    )
}

pub fn build_oauth_config(
    state: &SharedState,
    server: &mcp_servers::Model,
) -> Result<McpOAuthConfig, AppError> {
    let client_id = server
        .client_id
        .clone()
        .ok_or(AppError::ServiceTemporarilyUnavailable)?;
    let client_secret = match server.client_secret.as_deref() {
        Some(secret) => Some(
            decrypt_key(&state.settings.auth.app_key, secret)
                .map_err(|_| AppError::ServiceTemporarilyUnavailable)?,
        ),
        None => None,
    };
    oauth_config_from_connection(&server.connection_config, &client_id, client_secret).map_err(
        |e| {
            eprintln!("mcp oauth config error: {e}");
            AppError::ServiceTemporarilyUnavailable
        },
    )
}

#[derive(Clone)]
pub struct McpOauthPrompt {
    pub authorization_url: String,
    pub server_name: String,
    pub broker_connection_id: Option<Uuid>,
}

#[derive(Serialize)]
pub struct McpOauthRequiredEvent {
    pub text: String,
    pub server_id: Uuid,
    pub server_name: String,
    pub authorization_url: String,
    pub tool_name: String,
    pub tool_call_id: Option<String>,
}

#[derive(Serialize)]
pub struct McpOauthErrorPayload {
    pub error: String,
    pub is_error: bool,
    pub authorization_url: String,
    pub server_id: Uuid,
    pub server_name: String,
}

pub fn build_mcp_server_context(
    servers: &[McpServerSummary],
    tool_lookup: &HashMap<String, McpToolDescriptor>,
) -> Option<String> {
    if servers.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    lines.push("MCP servers selected for this request:".to_string());
    for server in servers {
        let short_id = mcp_server_short_id(&server.server_id);
        let mut line = format!(
            "- {} (id: {}, short: {})",
            server.name, server.server_id, short_id
        );
        if let Some(description) = server
            .description
            .as_ref()
            .map(|text| text.trim())
            .filter(|text| !text.is_empty())
        {
            line.push_str(&format!(" — {}", description));
        }
        lines.push(line);
    }
    lines.push(
        "Tools starting with mcp__<short>__ map to the corresponding server above.".to_string(),
    );
    let has_sqlx_query_tool = tool_lookup.values().any(|tool| {
        tool.original_name == "sql_query" && tool.server_name.to_ascii_lowercase().contains("sqlx")
    });
    if has_sqlx_query_tool {
        lines.push("SQL dialect hint: The sqlx MCP server uses PostgreSQL. Do not use sqlite_master, PRAGMA, or SHOW TABLES.".to_string());
        lines.push(
            "Use PostgreSQL catalog queries such as information_schema.tables when listing tables."
                .to_string(),
        );
    }
    Some(lines.join("\n"))
}

pub fn resolve_mcp_tool_descriptor<'a>(
    lookup: &'a HashMap<String, McpToolDescriptor>,
    tool_name: &str,
) -> Option<&'a McpToolDescriptor> {
    if let Some(found) = lookup.get(tool_name) {
        return Some(found);
    }
    let is_mcp_name = tool_name.starts_with("mcp__");
    let full_prefix = if is_mcp_name {
        Some(format!("{tool_name}__"))
    } else {
        None
    };
    // Only valid when there are 3+ double-underscore separators; otherwise rsplit_once
    // would strip the tool name itself and yield a server-only prefix that matches
    // every tool on the same server.
    let truncated_prefix = if is_mcp_name && tool_name.matches("__").count() >= 3 {
        tool_name
            .rsplit_once("__")
            .map(|(prefix, _)| format!("{prefix}__"))
    } else {
        None
    };

    let matches: Vec<&McpToolDescriptor> = lookup
        .iter()
        .filter_map(|(name, descriptor)| {
            if !is_mcp_name && descriptor.original_name == tool_name {
                return Some(descriptor);
            }
            if !is_mcp_name {
                return None;
            }
            if full_prefix
                .as_ref()
                .map(|prefix| name.starts_with(prefix))
                .unwrap_or(false)
            {
                return Some(descriptor);
            }
            if truncated_prefix
                .as_ref()
                .map(|prefix| name.starts_with(prefix))
                .unwrap_or(false)
            {
                return Some(descriptor);
            }
            None
        })
        .collect();

    if matches.len() == 1 {
        matches.first().copied()
    } else {
        None
    }
}

pub async fn build_mcp_oauth_prompt(
    state: &SharedState,
    server_id: Uuid,
    user_id: Uuid,
) -> Result<McpOauthPrompt, AppError> {
    start_oauth_authorization(state, server_id, user_id, None).await
}

async fn start_native_broker_connection(
    state: &SharedState,
    server: &mcp_servers::Model,
    user_id: Uuid,
) -> Result<
    Option<crate::dto::connectors::ConnectorConnection>,
    crate::services::connector_broker::ConnectorError,
> {
    let Some(native) =
        crate::services::native_connector_broker::identity(&server.connection_config)?
    else {
        return Ok(None);
    };
    Ok(Some(
        crate::services::connectors_helpers::start_connection(
            state,
            user_id,
            native.plugin_id,
            crate::dto::connectors::ConnectConnectorRequest {
                version: native.plugin_version,
                server_id: Some(server.id),
            },
        )
        .await?,
    ))
}

fn broker_authorize_response(
    id: Uuid,
    status: crate::models::connectors::ConnectorStatus,
    authorization_url: Option<String>,
) -> crate::dto::mcp::McpAuthorize {
    use crate::models::connectors::ConnectorStatus;
    let connected = status == ConnectorStatus::Connected;
    crate::dto::mcp::McpAuthorize {
        success: matches!(
            status,
            ConnectorStatus::Connected
                | ConnectorStatus::Pending
                | ConnectorStatus::AwaitingConfirmation
        ),
        message: Some(
            if connected {
                "Already connected"
            } else if authorization_url.is_some() {
                "Authorize via provided URL"
            } else {
                "Connection status available"
            }
            .into(),
        ),
        authorization_url,
        broker_connection_id: Some(id),
        status: Some(status),
    }
}

pub async fn authorize_user_mcp_connection(
    state: &SharedState,
    server_id: Uuid,
    user_id: Uuid,
    redirect_uri: Option<&str>,
) -> Result<crate::dto::mcp::McpAuthorize, crate::services::connector_broker::ConnectorError> {
    let server = require_server_access(state, user_id, server_id).await?;
    if let Some(connection) = start_native_broker_connection(state, &server, user_id).await? {
        return Ok(broker_authorize_response(
            connection.id,
            connection.status,
            connection.authorization_url,
        ));
    }
    let prompt = start_server_oauth_authorization(state, server, user_id, redirect_uri).await?;
    Ok(crate::dto::mcp::McpAuthorize {
        success: true,
        authorization_url: Some(prompt.authorization_url),
        message: Some("Authorize via provided URL".into()),
        broker_connection_id: prompt.broker_connection_id,
        status: None,
    })
}

pub async fn start_oauth_authorization(
    state: &SharedState,
    server_id: Uuid,
    user_id: Uuid,
    redirect_uri: Option<&str>,
) -> Result<McpOauthPrompt, AppError> {
    let server = require_server_access(state, user_id, server_id).await?;
    start_server_oauth_authorization(state, server, user_id, redirect_uri).await
}

async fn start_server_oauth_authorization(
    state: &SharedState,
    server: mcp_servers::Model,
    user_id: Uuid,
    redirect_uri: Option<&str>,
) -> Result<McpOauthPrompt, AppError> {
    let server_id = server.id;
    if let Some(connection) = start_native_broker_connection(state, &server, user_id).await? {
        return Ok(McpOauthPrompt {
            // Connected or awaiting-confirmation connections have no authorization step left to start.
            authorization_url: connection.authorization_url.ok_or(AppError::DbConflict)?,
            server_name: server.name,
            broker_connection_id: Some(connection.id),
        });
    }
    if server.connection_config.get("connector_plugin").is_some() {
        let plugin = crate::services::mcp_plugin_helpers::compile_plugin(
            &server.connection_config,
            server.transport_type,
            server.url.as_deref(),
        )
        .map_err(|_| AppError::ResourceNotFound)?;
        if plugin
            .is_some_and(|plugin| plugin.manifest().auth != connector_plugin::ConnectorAuth::Oauth2)
        {
            return Err(AppError::ResourceNotFound);
        }
    }

    if let Some(authorization_url) =
        crate::services::connectors_helpers::pending_authorization(state, user_id, server_id)
            .await?
    {
        return Ok(McpOauthPrompt {
            authorization_url,
            server_name: server.name,
            broker_connection_id: None,
        });
    }

    if !matches!(
        server.transport_type,
        McpTransportType::Http | McpTransportType::Sse
    ) {
        return Err(AppError::ServiceTemporarilyUnavailable);
    }

    let redirect_uri = redirect_uri.and_then(|candidate| {
        let allowed = allowed_redirect_uri(candidate, &state.settings.auth.redirect_url);
        if allowed.is_none() {
            eprintln!("mcp oauth redirect_uri rejected: not relative and not on the app origin");
        }
        allowed
    });

    let oauth_config = build_oauth_config(state, &server)?;
    let authorization = build_authorization_url(&oauth_config).map_err(|e| {
        eprintln!("mcp oauth authorize url error: {e}");
        AppError::ServiceTemporarilyUnavailable
    })?;

    let now = Utc::now();
    let expires_at = now + Duration::minutes(10);
    let model = mcp_oauth_states::ActiveModel {
        id: Set(Uuid::new_v4()),
        server_id: Set(server_id),
        user_id: Set(user_id),
        state: Set(authorization.state.clone()),
        pkce_verifier: Set(authorization.pkce_verifier.clone()),
        redirect_uri: Set(redirect_uri),
        expires_at: Set(Some(expires_at)),
        created_at: Set(now),
    };
    model.insert(&state.database).await.map_err(|e| {
        eprintln!("mcp oauth state insert error: {e}");
        AppError::DbTimeout
    })?;

    Ok(McpOauthPrompt {
        authorization_url: authorization.authorization_url,
        server_name: server.name,
        broker_connection_id: None,
    })
}

pub async fn complete_oauth_authorization(
    state: &SharedState,
    caller_user_id: Uuid,
    callback: McpOauthCallbackQuery,
) -> Result<Response, AppError> {
    let oauth_state = mcp_oauth_states::Entity::find()
        .filter(mcp_oauth_states::Column::State.eq(callback.state.clone()))
        .one(&state.database)
        .await
        .map_err(|e| {
            eprintln!("mcp oauth state lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    if oauth_state.user_id != caller_user_id {
        return Err(AppError::ResourceNotFound);
    }
    let _lock = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state
            .mcp_refresh_locks
            .lock(caller_user_id, oauth_state.server_id),
    )
    .await
    .map_err(|_| AppError::ServiceTemporarilyUnavailable)?;
    let oauth_state = mcp_oauth_states::Entity::find_by_id(oauth_state.id)
        .one(&state.database)
        .await
        .map_err(|_| AppError::DbTimeout)?
        .ok_or(AppError::ResourceNotFound)?;

    match check_oauth_state(&oauth_state, caller_user_id, Utc::now()) {
        Ok(()) => {}
        Err(OAuthStateRejection::Expired) => {
            delete_oauth_state(state, oauth_state.id).await.ok();
            return Err(AppError::ResourceNotFound);
        }
        Err(OAuthStateRejection::StartedByAnotherUser) => {
            eprintln!(
                "mcp oauth callback rejected: state belongs to another user (server {})",
                oauth_state.server_id
            );
            return Err(AppError::ResourceNotFound);
        }
    }

    let redirect_uri = oauth_state
        .redirect_uri
        .as_deref()
        .and_then(|uri| allowed_redirect_uri(uri, &state.settings.auth.redirect_url));

    if callback.error.is_some() {
        eprintln!(
            "mcp oauth consent rejected for server {}",
            oauth_state.server_id
        );
        finish_oauth_state(state, oauth_state.id, OAuthCallbackOutcome::ProviderError).await;
        return Ok(build_oauth_callback_response(
            redirect_uri.as_deref(),
            oauth_state.server_id,
            false,
        ));
    }

    let code = callback
        .code
        .ok_or(AppError::ValidationMissingField { field: "code" })?;

    let server = require_server_access(state, caller_user_id, oauth_state.server_id).await?;

    let oauth_config = build_oauth_config(state, &server)?;
    let exchange = exchange_code(
        &oauth_config,
        &code,
        &oauth_state.pkce_verifier,
        server_token_client(&server, &oauth_config)?,
    )
    .await;
    let outcome = OAuthCallbackOutcome::from_exchange(&exchange);
    if outcome != OAuthCallbackOutcome::CodeRedeemed {
        finish_oauth_state(state, oauth_state.id, outcome).await;
    }
    let tokens = exchange.map_err(|e| {
        eprintln!("mcp oauth token exchange error: {e}");
        AppError::ServiceTemporarilyUnavailable
    })?;

    let fresh = require_server_access(state, caller_user_id, server.id).await?;
    if oauth_binding_changed(&server, &fresh) {
        return Err(AppError::ResourceNotFound);
    }

    redeem_oauth_state(state, oauth_state.id, oauth_state.user_id, &server, tokens).await?;

    Ok(build_oauth_callback_response(
        redirect_uri.as_deref(),
        oauth_state.server_id,
        true,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OAuthCallbackOutcome {
    ProviderError,
    TokenEndpointUnreachable,
    CodeRejected,
    CodeRedeemed,
}

impl OAuthCallbackOutcome {
    fn from_exchange<T>(exchange: &Result<T, McpClientError>) -> Self {
        match exchange {
            Ok(_) => Self::CodeRedeemed,
            Err(McpClientError::OAuthUnreachable(_)) => Self::TokenEndpointUnreachable,
            Err(_) => Self::CodeRejected,
        }
    }

    // Only a token endpoint that never answered leaves the code unused, so only then can
    // the same callback be retried. Once the provider has seen the code the state is spent,
    // even if storing the tokens afterwards fails.
    fn consumes_state(self) -> bool {
        !matches!(self, Self::TokenEndpointUnreachable)
    }
}

// The state is removed in the same transaction that stores the tokens, so either both happen
// or neither does. A state left behind by a failed write belongs to a spent code: the provider
// rejects any retry, and that rejection consumes the state.
async fn redeem_oauth_state(
    state: &SharedState,
    oauth_state_id: Uuid,
    user_id: Uuid,
    server: &mcp_servers::Model,
    tokens: McpOAuthTokens,
) -> Result<(), AppError> {
    let txn = state.database.begin().await.map_err(|e| {
        eprintln!("mcp oauth redeem begin error: {e}");
        AppError::DbTimeout
    })?;
    redeem_oauth_state_with(
        &txn,
        &state.settings.auth.app_key,
        oauth_state_id,
        user_id,
        server,
        tokens,
    )
    .await?;
    txn.commit().await.map_err(|e| {
        eprintln!("mcp oauth redeem commit error: {e}");
        AppError::DbTimeout
    })
}

async fn redeem_oauth_state_with<C: ConnectionTrait>(
    txn: &C,
    app_key: &[u8; 32],
    oauth_state_id: Uuid,
    user_id: Uuid,
    server: &mcp_servers::Model,
    tokens: McpOAuthTokens,
) -> Result<(), AppError> {
    let fresh = mcp_servers::Entity::find_by_id(server.id)
        .lock_exclusive()
        .one(txn)
        .await
        .map_err(|_| AppError::DbTimeout)?
        .ok_or(AppError::ResourceNotFound)?;
    if !fresh.enabled || oauth_binding_changed(server, &fresh) {
        return Err(AppError::ResourceNotFound);
    }
    let removed = mcp_oauth_states::Entity::delete_by_id(oauth_state_id)
        .exec(txn)
        .await
        .map_err(|e| {
            eprintln!("mcp oauth state delete error: {e}");
            AppError::DbTimeout
        })?;
    if removed.rows_affected != 1 {
        return Err(AppError::ResourceNotFound);
    }
    store_oauth_tokens_with(txn, app_key, user_id, server.id, &server.name, tokens).await
}

fn oauth_binding_changed(old: &mcp_servers::Model, current: &mcp_servers::Model) -> bool {
    old.connection_config != current.connection_config
        || old.url != current.url
        || old.transport_type != current.transport_type
        || old.client_id != current.client_id
        || old.client_secret != current.client_secret
}

pub(crate) async fn require_server_access(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
) -> Result<mcp_servers::Model, AppError> {
    let owner = users::Entity::find_by_id(user)
        .one(&state.database)
        .await
        .map_err(|_| AppError::DbTimeout)?
        .ok_or(AppError::ResourceNotFound)?;
    if owner.status != users::UserStatus::Active {
        return Err(AppError::ResourceNotFound);
    }
    let server = mcp_servers::Entity::find_by_id(server)
        .one(&state.database)
        .await
        .map_err(|_| AppError::DbTimeout)?
        .ok_or(AppError::ResourceNotFound)?;
    if !server.enabled {
        return Err(AppError::ResourceNotFound);
    }
    if usable_server_ids(&state.database, user, std::slice::from_ref(&server))
        .await?
        .is_empty()
    {
        return Err(AppError::ResourceNotFound);
    }
    Ok(server)
}

// Best-effort for rejected codes and provider-reported errors: the provider won't accept the
// code again, and the state expires on its own.
async fn finish_oauth_state(
    state: &SharedState,
    oauth_state_id: Uuid,
    outcome: OAuthCallbackOutcome,
) {
    if outcome.consumes_state()
        && let Err(e) = delete_oauth_state(state, oauth_state_id).await
    {
        eprintln!("mcp oauth state cleanup failed, it expires on its own: {e:?}");
    }
}

async fn delete_oauth_state(state: &SharedState, oauth_state_id: Uuid) -> Result<bool, AppError> {
    let deleted = mcp_oauth_states::Entity::delete_by_id(oauth_state_id)
        .exec(&state.database)
        .await
        .map_err(|e| {
            eprintln!("mcp oauth state delete error: {e}");
            AppError::DbTimeout
        })?;
    Ok(deleted.rows_affected == 1)
}

#[cfg(test)]
mod tests {
    use super::{OAuthCallbackOutcome, retain_refresh_token};

    async fn fixture_server(
        txn: &sea_orm::DatabaseTransaction,
    ) -> crate::models::mcp_servers::Model {
        use crate::models::mcp_servers::{self, McpDefaultAccess, McpTransportType};
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};
        let now = chrono::Utc::now();
        mcp_servers::ActiveModel {
            id: Set(uuid::Uuid::new_v4()),
            name: Set("Fixture connector".into()),
            description: Set(None),
            icon: Set(None),
            transport_type: Set(McpTransportType::Http),
            url: Set(Some("https://fixture.example/mcp".into())),
            connection_config: Set(serde_json::json!({})),
            client_id: Set(None),
            client_secret: Set(None),
            enabled: Set(true),
            status: Set(Some("disconnected".into())),
            status_message: Set(None),
            tool_count: Set(0),
            default_access: Set(McpDefaultAccess::AllUsers),
            last_connected_at: Set(None),
            last_synced_at: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(txn)
        .await
        .unwrap()
    }

    #[test]
    fn synced_tools_keep_title_hints_and_output_schema() {
        use crate::models::mcp_tools;
        use rmcp::model::{Tool, ToolAnnotations};
        use sea_orm::ActiveValue;
        use std::sync::Arc;

        let schema = Arc::new(serde_json::Map::new());
        let mut tool = Tool::new("search_issues", "Search", schema.clone());
        let mut annotations = ToolAnnotations::new();
        annotations.title = Some("Search issues".into());
        annotations.read_only_hint = Some(true);
        annotations.destructive_hint = Some(false);
        tool.annotations = Some(annotations);
        tool.output_schema = Some(schema);
        let mut model = mcp_tools::ActiveModel::default();
        super::set_tool_details(&mut model, &tool);
        assert_eq!(model.title, ActiveValue::Set(Some("Search issues".into())));
        assert_eq!(model.is_read_only, ActiveValue::Set(true));
        assert_eq!(model.destructive_hint, ActiveValue::Set(Some(false)));
        assert_eq!(model.idempotent_hint, ActiveValue::Set(None));
        assert_eq!(
            model.output_schema,
            ActiveValue::Set(Some(serde_json::json!({})))
        );

        tool.title = Some("Find issues".into());
        tool.annotations = None;
        tool.output_schema = None;
        super::set_tool_details(&mut model, &tool);
        assert_eq!(model.title, ActiveValue::Set(Some("Find issues".into())));
        assert_eq!(model.is_read_only, ActiveValue::Set(false));
        assert_eq!(model.destructive_hint, ActiveValue::Set(None));
        assert_eq!(model.output_schema, ActiveValue::Set(None));
    }
    use crate::services::mcp_client::{McpClientError, McpOAuthTokens};

    #[test]
    fn connected_broker_authorization_returns_status_without_requiring_another_url() {
        use crate::models::connectors::ConnectorStatus;
        let reply = super::broker_authorize_response(
            uuid::Uuid::new_v4(),
            ConnectorStatus::Connected,
            None,
        );
        assert!(reply.success);
        assert!(reply.authorization_url.is_none());
        assert!(reply.broker_connection_id.is_some());
        assert_eq!(serde_json::to_value(reply).unwrap()["status"], "connected");
    }

    #[test]
    fn pending_and_terminal_broker_statuses_are_not_reported_as_already_connected() {
        use crate::models::connectors::ConnectorStatus;
        let pending = super::broker_authorize_response(
            uuid::Uuid::new_v4(),
            ConnectorStatus::Pending,
            Some("https://service.example/consent".into()),
        );
        assert!(pending.success);
        assert!(pending.authorization_url.is_some());
        let awaiting = super::broker_authorize_response(
            uuid::Uuid::new_v4(),
            ConnectorStatus::AwaitingConfirmation,
            None,
        );
        assert!(awaiting.success);
        assert_eq!(awaiting.status, Some(ConnectorStatus::AwaitingConfirmation));
        let revoked =
            super::broker_authorize_response(uuid::Uuid::new_v4(), ConnectorStatus::Revoked, None);
        assert!(!revoked.success);
        assert!(revoked.authorization_url.is_none());
    }

    #[tokio::test]
    #[ignore = "requires DB_URL pointing at the isolated grengin_security_test database"]
    async fn refresh_cannot_undo_disconnect_reauthorization_or_deletion() {
        use super::*;
        use sea_orm::{Database, IntoActiveModel};
        let url = std::env::var("DB_URL").expect("test DB URL");
        assert_eq!(
            url::Url::parse(&url).unwrap().path(),
            "/grengin_security_test"
        );
        let db = Database::connect(url).await.unwrap();
        let txn = db.begin().await.unwrap();
        let user = users::Entity::find()
            .one(&txn)
            .await
            .unwrap()
            .expect("fixture user");
        let server = fixture_server(&txn).await;
        mcp_connections::Entity::delete_many()
            .filter(mcp_connections::Column::UserId.eq(user.id))
            .filter(mcp_connections::Column::ServerId.eq(server.id))
            .exec(&txn)
            .await
            .unwrap();
        let key = [7u8; 32];
        let now = Utc::now();
        let existing = mcp_connections::ActiveModel {
            id: Set(Uuid::new_v4()),
            user_id: Set(user.id),
            server_id: Set(server.id),
            server_name: Set(server.name),
            connected: Set(true),
            connected_at: Set(Some(now)),
            expires_at: Set(Some(now)),
            scopes: Set(Some(serde_json::json!(["existing-scope"]))),
            token_type: Set(Some("Bearer".into())),
            access_token: Set(Some(seal_token(&key, "old-access").unwrap())),
            refresh_token: Set(Some(seal_token(&key, "old-refresh").unwrap())),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&txn)
        .await
        .unwrap();
        let mut disconnected = existing.clone().into_active_model();
        disconnected.connected = Set(false);
        disconnected.access_token = Set(None);
        disconnected.refresh_token = Set(None);
        disconnected.updated_at = Set(now + Duration::seconds(1));
        let disconnected = disconnected.update(&txn).await.unwrap();
        assert!(
            !store_refreshed_oauth_tokens(&txn, &key, &existing, tokens(Some("late")))
                .await
                .unwrap()
        );
        let row = mcp_connections::Entity::find_by_id(existing.id)
            .one(&txn)
            .await
            .unwrap()
            .unwrap();
        assert!(!row.connected);
        assert_eq!(row.access_token, None);
        let mut reauthorized = disconnected.into_active_model();
        reauthorized.connected = Set(true);
        reauthorized.updated_at = Set(now + Duration::seconds(2));
        let reauthorized = reauthorized.update(&txn).await.unwrap();
        assert!(
            !store_refreshed_oauth_tokens(&txn, &key, &existing, tokens(Some("late")))
                .await
                .unwrap()
        );
        let refreshed = retain_refresh_token(tokens(None), "old-refresh");
        assert!(
            store_refreshed_oauth_tokens(&txn, &key, &reauthorized, refreshed)
                .await
                .unwrap()
        );
        let row = mcp_connections::Entity::find_by_id(existing.id)
            .one(&txn)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            StoredToken::open(&key, row.refresh_token.as_deref().unwrap())
                .unwrap()
                .secret(),
            "old-refresh"
        );
        assert_eq!(row.scopes, Some(serde_json::json!(["existing-scope"])));
        assert_eq!(row.token_type.as_deref(), Some("Bearer"));
        mcp_connections::Entity::delete_by_id(existing.id)
            .exec(&txn)
            .await
            .unwrap();
        assert!(
            !store_refreshed_oauth_tokens(&txn, &key, &row, tokens(Some("late")))
                .await
                .unwrap()
        );
        assert!(
            mcp_connections::Entity::find_by_id(existing.id)
                .one(&txn)
                .await
                .unwrap()
                .is_none()
        );
        txn.rollback().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires DB_URL pointing at the isolated grengin_security_test database"]
    async fn disconnect_withdraws_sign_ins_whose_callback_arrives_or_finishes_later() {
        use super::*;
        use sea_orm::Database;
        async fn pending_sign_in<C: ConnectionTrait>(
            db: &C,
            user_id: Uuid,
            server_id: Uuid,
        ) -> mcp_oauth_states::Model {
            let now = Utc::now();
            mcp_oauth_states::ActiveModel {
                id: Set(Uuid::new_v4()),
                server_id: Set(server_id),
                user_id: Set(user_id),
                state: Set(Uuid::new_v4().to_string()),
                pkce_verifier: Set("verifier".into()),
                redirect_uri: Set(None),
                expires_at: Set(Some(now + Duration::minutes(10))),
                created_at: Set(now),
            }
            .insert(db)
            .await
            .unwrap()
        }

        let url = std::env::var("DB_URL").expect("test DB URL");
        assert_eq!(
            url::Url::parse(&url).unwrap().path(),
            "/grengin_security_test"
        );
        let db = Database::connect(url).await.unwrap();
        let txn = db.begin().await.unwrap();
        let users = users::Entity::find().limit(2).all(&txn).await.unwrap();
        let (user, other) = (users[0].id, users.get(1).expect("two fixture users").id);
        let server = fixture_server(&txn).await;
        mcp_oauth_states::Entity::delete_many()
            .filter(mcp_oauth_states::Column::ServerId.eq(server.id))
            .exec(&txn)
            .await
            .unwrap();
        let key = [7u8; 32];

        // Callback delivered after the disconnect.
        let undelivered = pending_sign_in(&txn, user, server.id).await;
        // Callback that already read its state and is exchanging the code at the provider.
        let exchanging = pending_sign_in(&txn, user, server.id).await;
        let unrelated = pending_sign_in(&txn, other, server.id).await;
        upsert_connection_with(&txn, user, server.id, false)
            .await
            .unwrap();

        for withdrawn in [undelivered.id, exchanging.id] {
            assert!(matches!(
                redeem_oauth_state_with(&txn, &key, withdrawn, user, &server, tokens(Some("late")))
                    .await,
                Err(AppError::ResourceNotFound)
            ));
        }
        let row = mcp_connections::Entity::find()
            .filter(mcp_connections::Column::UserId.eq(user))
            .filter(mcp_connections::Column::ServerId.eq(server.id))
            .one(&txn)
            .await
            .unwrap()
            .unwrap();
        assert!(!row.connected);
        assert_eq!(row.access_token, None);

        redeem_oauth_state_with(
            &txn,
            &key,
            unrelated.id,
            other,
            &server,
            tokens(Some("theirs")),
        )
        .await
        .expect("another user's sign-in is untouched");
        txn.rollback().await.unwrap();
    }

    fn tokens(refresh_token: Option<&str>) -> McpOAuthTokens {
        McpOAuthTokens {
            access_token: "new-access".into(),
            refresh_token: refresh_token.map(ToOwned::to_owned),
            expires_at: None,
            scopes: Vec::new(),
            token_type: None,
        }
    }

    #[test]
    fn refresh_without_rotation_retains_the_previous_refresh_token() {
        let refreshed = retain_refresh_token(tokens(None), "previous-refresh");
        assert_eq!(refreshed.refresh_token.as_deref(), Some("previous-refresh"));
        assert_eq!(refreshed.access_token, "new-access");
    }

    #[test]
    fn refresh_rotation_replaces_the_previous_refresh_token() {
        assert_eq!(
            retain_refresh_token(tokens(Some("rotated")), "previous")
                .refresh_token
                .as_deref(),
            Some("rotated")
        );
    }

    #[test]
    fn unreachable_token_endpoint_keeps_the_oauth_state_for_a_retry() {
        let exchange: Result<(), _> = Err(McpClientError::OAuthUnreachable("refused".into()));
        let outcome = OAuthCallbackOutcome::from_exchange(&exchange);
        assert_eq!(outcome, OAuthCallbackOutcome::TokenEndpointUnreachable);
        assert!(!outcome.consumes_state());
    }

    #[test]
    fn rejected_code_consumes_the_oauth_state() {
        let exchange: Result<(), _> = Err(McpClientError::OAuth("invalid_grant".into()));
        let outcome = OAuthCallbackOutcome::from_exchange(&exchange);
        assert_eq!(outcome, OAuthCallbackOutcome::CodeRejected);
        assert!(outcome.consumes_state());
    }

    #[test]
    fn redeemed_code_consumes_the_oauth_state_before_tokens_are_stored() {
        let outcome = OAuthCallbackOutcome::from_exchange(&Ok::<(), McpClientError>(()));
        assert_eq!(outcome, OAuthCallbackOutcome::CodeRedeemed);
        assert!(outcome.consumes_state());
    }

    #[test]
    fn provider_reported_errors_consume_the_oauth_state() {
        assert!(OAuthCallbackOutcome::ProviderError.consumes_state());
    }
}
