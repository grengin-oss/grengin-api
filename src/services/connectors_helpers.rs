// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    dto::connector_console::ConnectorConnectionState,
    dto::connectors::{
        BrokerStatus, BrokerToken, CompleteConnectorRequest, ConnectConnectorRequest,
        ConnectorConnection,
    },
    error::AppError,
    models::{
        connectors::{self, ConnectorStatus},
        mcp_connections,
        mcp_servers::{self, McpTransportType},
        users::{self, UserStatus},
    },
    services::{
        auth_audit::record_auth_event,
        connector_broker::{BrokerIssue, ConnectorBroker, ConnectorError, random_secret},
        connector_chat_tools::clear_chat_preference,
        connector_tokens::IssuedToken,
        mcp_oauth::{OAuthRefreshLocks, StoredToken, seal_token},
        mcp_tools::usable_server_ids,
        native_connector_broker::{
            NativeBrokerIdentity, identity as native_identity, same_binding,
        },
    },
    state::SharedState,
};
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, Condition, ConnectionTrait, EntityTrait, PaginatorTrait,
    QueryFilter, QueryOrder, QuerySelect, QueryTrait, Set, TransactionTrait,
};
use serde_json::json;
use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};
use uuid::Uuid;

static LOCKS: LazyLock<OAuthRefreshLocks> = LazyLock::new(OAuthRefreshLocks::default);
static CREATION_LOCKS: LazyLock<OAuthRefreshLocks> = LazyLock::new(OAuthRefreshLocks::default);
static START_LIMITER: LazyLock<crate::services::connector_limits::ConnectorStartLimiter> =
    LazyLock::new(Default::default);

fn database_error(error: sea_orm::DbErr) -> AppError {
    eprintln!("connector database operation failed: {error}");
    if matches!(
        error.sql_err(),
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
    ) {
        return AppError::DbConflict;
    }
    AppError::DbTimeout
}

pub fn valid_catalog_selection(key: &str, version: &str) -> bool {
    let key_valid = !key.is_empty()
        && key.len() <= 63
        && key.as_bytes()[0].is_ascii_lowercase()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    let parts = version.split('.').collect::<Vec<_>>();
    key_valid
        && parts.len() == 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part.len() <= 9
                && (part.len() == 1 || !part.starts_with('0'))
                && part.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn lock_id(key: &str) -> Uuid {
    let digest = openssl::sha::sha256(key.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::from_bytes(bytes)
}

fn public(row: connectors::Model) -> ConnectorConnection {
    ConnectorConnection {
        id: row.id,
        connector_key: row.connector_key,
        catalog_version: row.catalog_version,
        server_id: row.server_id,
        status: row.status.clone(),
        revocation_pending: matches!(
            row.status,
            ConnectorStatus::Revoked | ConnectorStatus::Expired | ConnectorStatus::Failed
        ) && row.encrypted_grant.is_some(),
        provider_revocation: None,
        scopes: serde_json::from_value(row.scopes).unwrap_or_default(),
        expires_at: row.expires_at,
        connected_at: row.connected_at,
        authorization_url: (row.status == ConnectorStatus::Pending)
            .then_some(row.authorization_url)
            .flatten(),
    }
}

async fn owned(state: &SharedState, user: Uuid, id: Uuid) -> Result<connectors::Model, AppError> {
    connectors::Entity::find_by_id(id)
        .filter(connectors::Column::UserId.eq(user))
        .one(&state.database)
        .await
        .map_err(database_error)?
        .ok_or(AppError::ResourceNotFound)
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct StoredGrant {
    grant: String,
    native: NativeBrokerIdentity,
}

fn opened_grant(
    state: &SharedState,
    row: &connectors::Model,
) -> Result<(String, Option<NativeBrokerIdentity>), AppError> {
    let stored = row
        .encrypted_grant
        .as_deref()
        .ok_or(AppError::ResourceNotFound)?;
    match StoredToken::open(&state.settings.auth.app_key, stored)
        .map_err(|_| AppError::ServiceTemporarilyUnavailable)?
    {
        StoredToken::Sealed(secret) => {
            if secret.starts_with('{') {
                let stored: StoredGrant = serde_json::from_str(&secret)
                    .map_err(|_| AppError::ServiceTemporarilyUnavailable)?;
                Ok((stored.grant, Some(stored.native)))
            } else {
                Ok((secret, None))
            }
        }
        StoredToken::LegacyPlaintext(_) => Err(AppError::ServiceTemporarilyUnavailable),
    }
}

fn grant(state: &SharedState, row: &connectors::Model) -> Result<String, AppError> {
    opened_grant(state, row).map(|(grant, _)| grant)
}

fn sealed_grant(
    state: &SharedState,
    native: Option<&NativeBrokerIdentity>,
) -> Result<String, AppError> {
    let secret = random_secret()?;
    let stored = match native {
        Some(native) => serde_json::to_string(&StoredGrant {
            grant: secret,
            native: native.clone(),
        })
        .map_err(|_| AppError::ServiceTemporarilyUnavailable)?,
        None => secret,
    };
    seal_token(&state.settings.auth.app_key, &stored)
}

async fn allowed_server(
    state: &SharedState,
    user: Uuid,
    id: Uuid,
    expected_url: Option<&str>,
) -> Result<Option<NativeBrokerIdentity>, AppError> {
    let server = mcp_servers::Entity::find_by_id(id)
        .one(&state.database)
        .await
        .map_err(database_error)?
        .ok_or(AppError::ResourceNotFound)?;
    if !server.enabled || server.transport_type != McpTransportType::Http {
        return Err(AppError::ResourceNotFound);
    }
    let native = native_identity(&server.connection_config)?;
    if server.connection_config.get("connector_plugin").is_some() {
        if native.is_none() {
            return Err(AppError::ResourceNotFound);
        }
        crate::services::mcp_plugin_config::compile_plugin(
            &server.connection_config,
            server.transport_type,
            server.url.as_deref(),
        )
        .map_err(|_| AppError::ResourceNotFound)?;
    } else if !server
        .connection_config
        .get("oauth")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(AppError::ResourceNotFound);
    }
    if let Some(expected) = expected_url
        && (url::Url::parse(&server.url.clone().unwrap_or_default()).ok()
            != url::Url::parse(expected).ok()
            || url::Url::parse(expected).is_err())
    {
        return Err(AppError::ResourceNotFound);
    }
    if usable_server_ids(&state.database, user, std::slice::from_ref(&server))
        .await?
        .is_empty()
    {
        return Err(AppError::ResourceNotFound);
    }
    Ok(native)
}

async fn allowed_connection(state: &SharedState, row: &connectors::Model) -> Result<(), AppError> {
    if let Some(server) = row.server_id {
        let current = allowed_server(state, row.user_id, server, row.mcp_url.as_deref()).await?;
        if !same_binding(current.as_ref(), opened_grant(state, row)?.1.as_ref()) {
            return Err(AppError::ResourceNotFound);
        }
    }
    Ok(())
}

async fn save_status(
    state: &SharedState,
    user: Uuid,
    row: connectors::Model,
    reply: BrokerStatus,
) -> Result<connectors::Model, AppError> {
    if reply.authorization_url.as_ref().is_some_and(|raw| {
        url::Url::parse(raw).map_or(true, |url| {
            url.scheme() != "https"
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
        })
    }) {
        return Err(AppError::ServiceTemporarilyUnavailable);
    }
    if reply.transport.as_deref() != Some("http")
        || reply
            .mcp_url
            .as_deref()
            .and_then(|url| url::Url::parse(url).ok())
            .is_none_or(|url| url.scheme() != "https")
    {
        return Err(AppError::ServiceTemporarilyUnavailable);
    }
    if let Some(server) = row.server_id {
        allowed_server(state, user, server, reply.mcp_url.as_deref()).await?;
        allowed_connection(state, &row).await?;
    }
    if let Some(previous) = row.mcp_url.as_ref()
        && reply.mcp_url.as_ref() != Some(previous)
    {
        return Err(AppError::ServiceTemporarilyUnavailable);
    }
    // A connection marked failed locally (the provider rejected its token) stays failed even while
    // the broker still reports it connected; the user reconnects with a new connection.
    let status = if matches!(
        row.status,
        ConnectorStatus::Failed | ConnectorStatus::Expired
    ) && reply.status == ConnectorStatus::Connected
    {
        row.status.clone()
    } else {
        reply.status.clone()
    };
    let changed = row.status != status;
    let id = row.id;
    let newly_connected = status == ConnectorStatus::Connected && row.status != status;
    let mut model: connectors::ActiveModel = row.into();
    if newly_connected {
        model.connected_at = Set(Some(Utc::now()));
    }
    model.status = Set(status.clone());
    model.mcp_url = Set(reply.mcp_url);
    model.authorization_url = Set(if status == ConnectorStatus::Pending {
        reply.authorization_url
    } else {
        None
    });
    model.expires_at = Set(reply.expires_at);
    model.scopes = Set(json!(reply.scopes));
    model.updated_at = Set(Utc::now());
    if !reply.revocation_pending
        && matches!(
            reply.status,
            ConnectorStatus::Revoked | ConnectorStatus::Expired | ConnectorStatus::Failed
        )
    {
        model.encrypted_grant = Set(None);
    }
    let transaction = state.database.begin().await.map_err(database_error)?;
    let saved = model.update(&transaction).await.map_err(database_error)?;
    if changed {
        record_auth_event(
            &transaction,
            "connector.status_changed",
            Some(user),
            json!({"connection_id":id,"status":status}),
        )
        .await
        .map_err(|_| AppError::DbTimeout)?;
    }
    transaction.commit().await.map_err(database_error)?;
    Ok(saved)
}

async fn save_reconnect_required(
    state: &SharedState,
    user: Uuid,
    id: Uuid,
) -> Result<(), AppError> {
    let transaction = state.database.begin().await.map_err(database_error)?;
    // Only the connection that failed, and only while it is still connected: a disconnect or a
    // replacement since then is left alone.
    let updated = connectors::Entity::update_many()
        .set(connectors::ActiveModel {
            status: Set(ConnectorStatus::Failed),
            updated_at: Set(Utc::now()),
            ..Default::default()
        })
        .filter(connectors::Column::Id.eq(id))
        .filter(connectors::Column::UserId.eq(user))
        .filter(connectors::Column::Status.eq(ConnectorStatus::Connected))
        .exec(&transaction)
        .await
        .map_err(database_error)?;
    if updated.rows_affected == 0 {
        return Ok(());
    }
    record_auth_event(
        &transaction,
        "connector.status_changed",
        Some(user),
        json!({"connection_id":id,"status":ConnectorStatus::Failed,"reason":"reconnect_required"}),
    )
    .await
    .map_err(|_| AppError::DbTimeout)?;
    transaction.commit().await.map_err(database_error)
}

pub fn broker_connection_state(
    status: &ConnectorStatus,
    connected_at: Option<DateTime<Utc>>,
) -> ConnectorConnectionState {
    match status {
        ConnectorStatus::Connected => ConnectorConnectionState::Connected,
        // connected_at survives only while the user still wants the connector: a disconnect clears
        // it, a sign-in that never finished has none. A connection that stopped working, and its
        // replacement while the user signs in again, keep it.
        _ if connected_at.is_some() => ConnectorConnectionState::NeedsReconnect,
        _ => ConnectorConnectionState::NotConnected,
    }
}

pub async fn list_connections(
    state: &SharedState,
    user: Uuid,
) -> Result<Vec<ConnectorConnection>, AppError> {
    Ok(connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .all(&state.database)
        .await
        .map_err(database_error)?
        .into_iter()
        .map(public)
        .collect())
}

pub async fn start_connection(
    state: &SharedState,
    user: Uuid,
    key: String,
    request: ConnectConnectorRequest,
) -> Result<ConnectorConnection, ConnectorError> {
    if !valid_catalog_selection(&key, &request.version) {
        return Err(AppError::ResourceNotFound.into());
    }
    let redirect_uri = connector_redirect_uri(&state.settings.auth.redirect_url)?;
    START_LIMITER
        .admit(user, std::time::Instant::now())
        .map_err(|retry| ConnectorError::Broker(BrokerIssue::RateLimited(retry)))?;
    let _lock = LOCKS.lock(user, lock_id(&key)).await;
    let mut native = match request.server_id {
        Some(server) => allowed_server(state, user, server, None).await?,
        None => None,
    };
    if let Some(native) = native.as_mut() {
        native.distribution_version = state.discovery_catalog.connector_catalog_version().await;
    }
    if native
        .as_ref()
        .is_some_and(|native| native.plugin_id != key || native.plugin_version != request.version)
    {
        return Err(AppError::ResourceNotFound.into());
    }
    let broker = ConnectorBroker::from_env()?;
    let mut replaced_connected_at = None;
    // A connection that stopped working (failed, expired, or a disconnect still finishing) is
    // replaced: signing in again always gives a new connection with explicit consent. So is one
    // left by a removed connector, which would otherwise block signing in once it is added again.
    if let Some((previous, removed)) = connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .filter(connectors::Column::ConnectorKey.eq(&key))
        .one(&state.database)
        .await
        .map_err(database_error)?
        .map(|row| {
            let removed = request.server_id.is_some() && connector_removed(state, &row);
            (row, removed)
        })
        .filter(|(row, removed)| *removed || replaceable(row, &request, native.as_ref(), state))
    {
        if !removed {
            replaced_connected_at = previous.connected_at;
        }
        let retired = retire_connection(state, user, previous, Some(user), removed).await?;
        if retired.revocation_pending {
            return Err(AppError::DbConflict.into());
        }
    }
    let creation_lock = CREATION_LOCKS.lock(user, Uuid::nil()).await;
    let existing = connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .filter(connectors::Column::ConnectorKey.eq(&key))
        .one(&state.database)
        .await
        .map_err(database_error)?;
    let mut row = if let Some(existing) = existing {
        if existing.catalog_version != request.version
            || existing.server_id != request.server_id
            || !same_binding(opened_grant(state, &existing)?.1.as_ref(), native.as_ref())
        {
            return Err(AppError::DbConflict.into());
        }
        existing
    } else {
        if connectors::Entity::find()
            .filter(connectors::Column::UserId.eq(user))
            .count(&state.database)
            .await
            .map_err(database_error)?
            >= 64
        {
            return Err(ConnectorError::Broker(BrokerIssue::CapacityExceeded));
        }
        let timestamp = Utc::now();
        let model = connectors::ActiveModel {
            id: Set(Uuid::new_v4()),
            user_id: Set(user),
            connector_key: Set(key.clone()),
            catalog_version: Set(request.version.clone()),
            server_id: Set(request.server_id),
            status: Set(ConnectorStatus::Pending),
            encrypted_grant: Set(Some(sealed_grant(state, native.as_ref())?)),
            authorization_url: Set(None),
            mcp_url: Set(None),
            scopes: Set(json!([])),
            expires_at: Set(None),
            connected_at: Set(replaced_connected_at),
            created_at: Set(timestamp),
            updated_at: Set(timestamp),
        };
        let transaction = state.database.begin().await.map_err(database_error)?;
        let row = model.insert(&transaction).await.map_err(database_error)?;
        record_auth_event(
            &transaction,
            "connector.started",
            Some(user),
            json!({"connection_id":row.id,"connector_key":key,"catalog_version":request.version}),
        )
        .await
        .map_err(|_| AppError::DbTimeout)?;
        transaction.commit().await.map_err(database_error)?;
        row
    };
    drop(creation_lock);
    if stopped(&row.status) {
        return Err(AppError::DbConflict.into());
    }
    let mut body = json!({"connection_id":row.id,"user_id":user,"connector_key":key,"version":request.version,
        "connection_grant":grant(state,&row)?,"redirect_uri":redirect_uri});
    // The broker replays a connection only for the catalog identity it first saw, so retries keep the sealed one.
    if let Some(native) = opened_grant(state, &row)?.1 {
        body["catalog_kind"] = json!("native");
        body["distribution_version"] = json!(native.distribution_version);
        body["manifest_sha256"] = json!(native.manifest_sha256);
    }
    let reply: BrokerStatus = broker.post("/v1/connectors/start", &body).await?;
    row = save_status(state, user, row, reply).await?;
    Ok(public(row))
}

fn replaceable(
    row: &connectors::Model,
    request: &ConnectConnectorRequest,
    native: Option<&NativeBrokerIdentity>,
    state: &SharedState,
) -> bool {
    stopped(&row.status)
        && row.catalog_version == request.version
        && row.server_id == request.server_id
        && (row.encrypted_grant.is_none()
            || opened_grant(state, row)
                .is_ok_and(|(_, sealed)| same_binding(sealed.as_ref(), native)))
}

// Removing a connector clears server_id, and a native sign-in never starts without one.
fn connector_removed(state: &SharedState, row: &connectors::Model) -> bool {
    row.server_id.is_none()
        && (row.status == ConnectorStatus::Revoked
            || row.encrypted_grant.is_none()
            || opened_grant(state, row).is_ok_and(|(_, native)| native.is_some()))
}

fn stopped(status: &ConnectorStatus) -> bool {
    matches!(
        status,
        ConnectorStatus::Expired | ConnectorStatus::Failed | ConnectorStatus::Revoked
    )
}

fn connector_redirect_uri(configured: &str) -> Result<String, AppError> {
    let mut url =
        url::Url::parse(configured).map_err(|_| AppError::ServiceTemporarilyUnavailable)?;
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(AppError::ServiceTemporarilyUnavailable);
    }
    url.set_path("/mcp/oauth/callback");
    Ok(url.into())
}

pub async fn connection_status(
    state: &SharedState,
    user: Uuid,
    id: Uuid,
) -> Result<ConnectorConnection, ConnectorError> {
    let row = owned(state, user, id).await?;
    let _lock = LOCKS.lock(user, lock_id(&row.connector_key)).await;
    let row = owned(state, user, id).await?;
    if row.encrypted_grant.is_none() || row.status == ConnectorStatus::Revoked {
        return Ok(public(row));
    }
    allowed_connection(state, &row).await?;
    let reply = ConnectorBroker::from_env()?
        .post(
            &format!("/v1/connectors/{id}/status"),
            &json!({"user_id":user,"connection_grant":grant(state,&row)?}),
        )
        .await?;
    Ok(public(save_status(state, user, row, reply).await?))
}

pub async fn disconnect_connection(
    state: &SharedState,
    user: Uuid,
    id: Uuid,
) -> Result<ConnectorConnection, ConnectorError> {
    disconnect_connection_as(state, user, id, Some(user)).await
}

async fn disconnect_connection_as(
    state: &SharedState,
    user: Uuid,
    id: Uuid,
    actor: Option<Uuid>,
) -> Result<ConnectorConnection, ConnectorError> {
    let row = owned(state, user, id).await?;
    let _lock = LOCKS.lock(user, lock_id(&row.connector_key)).await;
    let row = owned(state, user, id).await?;
    retire_connection(state, user, row, actor, true).await
}

// Caller holds the connector lock. A replacement keeps the user's chat switch; a disconnect forgets it.
async fn retire_connection(
    state: &SharedState,
    user: Uuid,
    mut row: connectors::Model,
    actor: Option<Uuid>,
    forget_choice: bool,
) -> Result<ConnectorConnection, ConnectorError> {
    let id = row.id;
    if row.status != ConnectorStatus::Revoked || (forget_choice && row.connected_at.is_some()) {
        let transaction = state.database.begin().await.map_err(database_error)?;
        let mut active: connectors::ActiveModel = row.into();
        active.status = Set(ConnectorStatus::Revoked);
        active.authorization_url = Set(None);
        if forget_choice {
            active.connected_at = Set(None);
        }
        active.updated_at = Set(Utc::now());
        row = active.update(&transaction).await.map_err(database_error)?;
        if forget_choice && let Some(server) = row.server_id {
            clear_chat_preference(&transaction, user, server).await?;
        }
        record_auth_event(
            &transaction,
            "connector.disconnect_requested",
            actor,
            json!({"connection_id":id,"owner_user_id":user,"system_cleanup":actor.is_none()}),
        )
        .await
        .map_err(|_| AppError::DbTimeout)?;
        transaction.commit().await.map_err(database_error)?;
    }
    let mut provider_revocation = None;
    if row.encrypted_grant.is_some() {
        let reply: BrokerStatus = ConnectorBroker::from_env()?
            .post(
                &format!("/v1/connectors/{id}/disconnect"),
                &json!({"user_id":user,"connection_grant":grant(state,&row)?}),
            )
            .await?;
        if reply.revocation_pending {
            let mut response = public(row);
            response.provider_revocation = reply.provider_revocation;
            return Ok(response);
        }
        provider_revocation = reply.provider_revocation;
    }
    let transaction = state.database.begin().await.map_err(database_error)?;
    if let Some(server) = row.server_id
        && let Some(legacy) = mcp_connections::Entity::find()
            .filter(mcp_connections::Column::UserId.eq(user))
            .filter(mcp_connections::Column::ServerId.eq(server))
            .one(&transaction)
            .await
            .map_err(database_error)?
    {
        let mut legacy: mcp_connections::ActiveModel = legacy.into();
        legacy.connected = Set(false);
        legacy.connected_at = Set(None);
        legacy.access_token = Set(None);
        legacy.refresh_token = Set(None);
        legacy.expires_at = Set(None);
        legacy.updated_at = Set(Utc::now());
        legacy.update(&transaction).await.map_err(database_error)?;
    }
    connectors::Entity::delete_by_id(id)
        .exec(&transaction)
        .await
        .map_err(database_error)?;
    record_auth_event(
        &transaction,
        "connector.disconnected",
        actor,
        json!({"connection_id":id,"owner_user_id":user,"system_cleanup":actor.is_none()}),
    )
    .await
    .map_err(|_| AppError::DbTimeout)?;
    transaction.commit().await.map_err(database_error)?;
    let mut result = public(row);
    result.status = ConnectorStatus::Revoked;
    result.revocation_pending = false;
    result.provider_revocation = provider_revocation;
    result.authorization_url = None;
    Ok(result)
}

fn cleanup_interval(raw: Option<&str>) -> Duration {
    Duration::from_secs(
        raw.and_then(|value| value.parse::<u64>().ok())
            .filter(|value| (5..=3600).contains(value))
            .unwrap_or(60),
    )
}

pub fn spawn_deleted_connector_cleanup(state: SharedState) {
    if ConnectorBroker::from_env().is_err() {
        return;
    }
    let period = cleanup_interval(
        std::env::var("GRENGIN_CONNECTOR_CLEANUP_INTERVAL_SECS")
            .ok()
            .as_deref(),
    );
    tokio::spawn(async move {
        if release_orphaned_connections(&state).await.is_err() {
            eprintln!("sign-ins of removed connectors were not released; retrying at next start");
        }
        let mut ticks = tokio::time::interval(period);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            if cleanup_deleted_connections(&state).await.is_err() {
                eprintln!("connector cleanup failed; retained credentials will be retried");
            }
        }
    });
}

fn released() -> connectors::ActiveModel {
    connectors::ActiveModel {
        status: Set(ConnectorStatus::Revoked),
        authorization_url: Set(None),
        connected_at: Set(None),
        updated_at: Set(Utc::now()),
        ..Default::default()
    }
}

// Ends every sign-in to a connector that is being removed. The grants stay until the cleanup has
// revoked them, so the removal itself never waits for the broker.
pub async fn release_server_connections<C: ConnectionTrait>(
    database: &C,
    server: Uuid,
) -> Result<(), AppError> {
    connectors::Entity::update_many()
        .set(released())
        .filter(connectors::Column::ServerId.eq(server))
        .exec(database)
        .await
        .map_err(database_error)?;
    Ok(())
}

// Releases before 1.0.5 left these sign-ins connected when their connector was removed.
async fn release_orphaned_connections(state: &SharedState) -> Result<(), AppError> {
    let orphans = connectors::Entity::find()
        .filter(connectors::Column::ServerId.is_null())
        .filter(connectors::Column::Status.ne(ConnectorStatus::Revoked))
        .filter(connectors::Column::EncryptedGrant.is_not_null())
        .all(&state.database)
        .await
        .map_err(database_error)?
        .into_iter()
        .filter(|row| connector_removed(state, row))
        .map(|row| row.id)
        .collect::<Vec<_>>();
    if orphans.is_empty() {
        return Ok(());
    }
    connectors::Entity::update_many()
        .set(released())
        .filter(connectors::Column::Id.is_in(orphans))
        .filter(connectors::Column::ServerId.is_null())
        .exec(&state.database)
        .await
        .map_err(database_error)?;
    Ok(())
}

async fn abandoned_connections(state: &SharedState) -> Result<Vec<connectors::Model>, AppError> {
    let deleted = users::Entity::find()
        .select_only()
        .column(users::Column::Id)
        .filter(users::Column::Status.eq(UserStatus::Deleted))
        .into_query();
    connectors::Entity::find()
        .filter(
            Condition::any()
                .add(connectors::Column::UserId.in_subquery(deleted))
                .add(
                    Condition::all()
                        .add(connectors::Column::ServerId.is_null())
                        .add(connectors::Column::Status.eq(ConnectorStatus::Revoked))
                        .add(connectors::Column::ConnectedAt.is_null()),
                ),
        )
        .order_by_asc(connectors::Column::UpdatedAt)
        .limit(5)
        .all(&state.database)
        .await
        .map_err(database_error)
}

async fn cleanup_deleted_connections(state: &SharedState) -> Result<(), AppError> {
    let rows = abandoned_connections(state).await?;
    let started = Instant::now();
    for row in rows {
        if started.elapsed() >= Duration::from_secs(20) {
            break;
        }
        let result = disconnect_connection_as(state, row.user_id, row.id, None).await;
        if !matches!(&result,Ok(response) if !response.revocation_pending) {
            // Rotate retries so one unavailable provider cannot starve the others.
            connectors::ActiveModel {
                id: Set(row.id),
                updated_at: Set(Utc::now()),
                ..Default::default()
            }
            .update(&state.database)
            .await
            .map_err(database_error)?;
        }
    }
    Ok(())
}

pub async fn complete_connection(
    state: &SharedState,
    user: Uuid,
    id: Uuid,
    request: CompleteConnectorRequest,
) -> Result<ConnectorConnection, ConnectorError> {
    if request.confirmation_code.len() != 64
        || !request
            .confirmation_code
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ConnectorError::Broker(BrokerIssue::InvalidRequest));
    }
    let row = owned(state, user, id).await?;
    let _lock = LOCKS.lock(user, lock_id(&row.connector_key)).await;
    let row = owned(state, user, id).await?;
    if row.status == ConnectorStatus::Revoked || row.encrypted_grant.is_none() {
        return Err(AppError::DbConflict.into());
    }
    allowed_connection(state, &row).await?;
    let reply:BrokerStatus=ConnectorBroker::from_env()?.post(&format!("/v1/connectors/{id}/complete"),
        &json!({"user_id":user,"connection_grant":grant(state,&row)?,"confirmation_code":request.confirmation_code})).await?;
    Ok(public(save_status(state, user, row, reply).await?))
}

pub async fn resolve_mcp_connection_token(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
    client_url: Option<&str>,
) -> Result<Option<Option<IssuedToken>>, AppError> {
    let row = connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .filter(connectors::Column::ServerId.eq(server))
        .one(&state.database)
        .await
        .map_err(database_error)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let _lock = LOCKS.lock(user, lock_id(&row.connector_key)).await;
    let mut row = owned(state, user, row.id).await?;
    // A stopped connection has no token to hand out, and once its grant is gone the access check
    // can't open it. Answering "no token" lets the caller tell needs-reconnect from never connected.
    if row.encrypted_grant.is_none() || stopped(&row.status) {
        return Ok(Some(None));
    }
    allowed_connection(state, &row).await?;
    if matches!(
        row.status,
        ConnectorStatus::Pending | ConnectorStatus::AwaitingConfirmation
    ) {
        let reply = ConnectorBroker::from_env()?
            .post(
                &format!("/v1/connectors/{}/status", row.id),
                &json!({"user_id":user,"connection_grant":grant(state,&row)?}),
            )
            .await?;
        row = save_status(state, user, row, reply).await?;
    }
    if row.status != ConnectorStatus::Connected {
        return Ok(Some(None));
    }
    if !same_mcp_endpoint(row.mcp_url.as_deref(), client_url) {
        return Err(AppError::ResourceNotFound);
    }
    let token: BrokerToken = match ConnectorBroker::from_env()?
        .post(
            &format!("/v1/connectors/{}/token", row.id),
            &json!({"user_id":user,"connection_grant":grant(state,&row)?}),
        )
        .await
    {
        Ok(token) => token,
        Err(ConnectorError::Broker(BrokerIssue::ReconnectRequired)) => {
            save_reconnect_required(state, user, row.id).await?;
            return Ok(Some(None));
        }
        Err(error) => return Err(error.into()),
    };
    if token.access_token.trim().is_empty()
        || token.access_token.len() > 16384
        || token.expires_at.is_some_and(|expiry| expiry <= Utc::now())
    {
        return Err(AppError::ServiceTemporarilyUnavailable);
    }
    Ok(Some(Some(IssuedToken::broker(token.access_token))))
}

fn same_mcp_endpoint(expected: Option<&str>, actual: Option<&str>) -> bool {
    let parse = |raw: Option<&str>| raw.and_then(|url| url::Url::parse(url).ok());
    match (parse(expected), parse(actual)) {
        (Some(expected), Some(actual)) => expected.scheme() == "https" && expected == actual,
        _ => false,
    }
}

pub async fn pending_authorization(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
) -> Result<Option<String>, AppError> {
    let row = connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .filter(connectors::Column::ServerId.eq(server))
        .one(&state.database)
        .await
        .map_err(database_error)?;
    if let Some(row) = row {
        let status = connection_status(state, user, row.id).await?;
        return status
            .authorization_url
            .map(Some)
            .ok_or(AppError::ServiceTemporarilyUnavailable);
    }
    Ok(None)
}

pub async fn cached_mcp_statuses(
    state: &SharedState,
    user: Uuid,
) -> Result<std::collections::HashMap<Uuid, ConnectorConnectionState>, AppError> {
    Ok(connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .all(&state.database)
        .await
        .map_err(database_error)?
        .into_iter()
        .filter_map(|row| {
            row.server_id
                .map(|id| (id, broker_connection_state(&row.status, row.connected_at)))
        })
        .collect())
}

pub async fn merge_mcp_connections(
    state: &SharedState,
    user: Uuid,
    mut existing: Vec<crate::dto::mcp::McpUserConnection>,
) -> Result<Vec<crate::dto::mcp::McpUserConnection>, AppError> {
    let rows = connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .all(&state.database)
        .await
        .map_err(database_error)?;
    let ids = rows
        .iter()
        .filter_map(|row| row.server_id)
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(existing);
    }
    let servers = mcp_servers::Entity::find()
        .filter(mcp_servers::Column::Id.is_in(ids))
        .all(&state.database)
        .await
        .map_err(database_error)?
        .into_iter()
        .map(|server| (server.id, server))
        .collect::<std::collections::HashMap<_, _>>();
    for row in rows {
        let Some(server) = row.server_id.and_then(|id| servers.get(&id)) else {
            continue;
        };
        existing.retain(|old| old.server_id != server.id);
        existing.push(crate::dto::mcp::McpUserConnection {
            server_id: server.id,
            server_name: server.name.clone(),
            description: server.description.clone(),
            connected: row.status == ConnectorStatus::Connected,
            connected_at: row.connected_at,
            expires_at: row.expires_at,
            scopes: serde_json::from_value(row.scopes).ok(),
        });
    }
    Ok(existing)
}

pub async fn disconnect_linked_connection(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
) -> Result<(), AppError> {
    let row = connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .filter(connectors::Column::ServerId.eq(server))
        .one(&state.database)
        .await
        .map_err(database_error)?;
    if let Some(row) = row {
        disconnect_connection(state, user, row.id).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connector_callback_is_derived_only_from_the_configured_instance() {
        for (base, callback) in [
            (
                "https://customer.example",
                "https://customer.example/mcp/oauth/callback",
            ),
            (
                "http://localhost:5173/",
                "http://localhost:5173/mcp/oauth/callback",
            ),
            (
                "http://127.0.0.2:5173",
                "http://127.0.0.2:5173/mcp/oauth/callback",
            ),
            ("http://[::1]:5173", "http://[::1]:5173/mcp/oauth/callback"),
        ] {
            assert_eq!(connector_redirect_uri(base).unwrap(), callback);
        }
        for base in [
            "",
            "javascript:alert(1)",
            "http://customer.example",
            "https://user:password@customer.example",
            "https://customer.example/path",
            "https://customer.example?next=elsewhere",
            "https://customer.example#fragment",
        ] {
            assert!(connector_redirect_uri(base).is_err());
        }
    }

    #[test]
    fn connector_start_cannot_override_the_instance_callback() {
        assert!(
            serde_json::from_value::<ConnectConnectorRequest>(json!({"version":"1.0.0"})).is_ok()
        );
        for key in ["redirect_uri", "return_url", "browser_state"] {
            let mut body = json!({"version":"1.0.0"});
            body[key] = json!("https://attacker.example/mcp/oauth/callback");
            assert!(serde_json::from_value::<ConnectConnectorRequest>(body).is_err());
        }
    }

    #[test]
    fn deleted_owner_cleanup_interval_is_bounded_and_defaults_safely() {
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("4"),
            Some("3601"),
            Some("invalid"),
            Some("-1"),
        ] {
            assert_eq!(cleanup_interval(value), Duration::from_secs(60));
        }
        assert_eq!(cleanup_interval(Some("5")), Duration::from_secs(5));
        assert_eq!(cleanup_interval(Some("3600")), Duration::from_secs(3600));
    }

    #[test]
    fn broker_credentials_bind_to_the_actual_client_not_just_the_current_database_row() {
        let expected = Some("https://vendor.test/mcp");
        assert!(same_mcp_endpoint(
            expected,
            Some("https://vendor.test:443/mcp")
        ));
        for url in [
            None,
            Some("https://other.test/mcp"),
            Some("https://vendor.test/other"),
            Some("http://vendor.test/mcp"),
        ] {
            assert!(!same_mcp_endpoint(expected, url));
        }
        let stale = crate::services::mcp_client::McpServerClient::new(
            Uuid::new_v4(),
            "stale client".into(),
            McpTransportType::Sse,
            expected.map(str::to_owned),
            json!({"sse_url":"https://other.test/events"}),
            None,
        );
        assert!(!same_mcp_endpoint(
            expected,
            stale.http_url_for_transport().ok()
        ));
    }

    #[test]
    fn catalog_selection_cannot_inject_paths_or_ambiguous_versions() {
        for (key, version) in [
            ("../google", "1.0.0"),
            ("Google", "1.0.0"),
            ("google", "01.0.0"),
            ("google", "1.0"),
            ("google", "1.0.0/../../x"),
        ] {
            assert!(!valid_catalog_selection(key, version));
        }
        assert!(valid_catalog_selection("google-calendar", "1.0.0"));
    }

    #[test]
    fn only_a_sign_in_that_stopped_working_needs_reconnect() {
        use ConnectorConnectionState::*;
        let signed_in = Some(Utc::now());
        assert_eq!(
            broker_connection_state(&ConnectorStatus::Connected, signed_in),
            Connected
        );
        // Stopped, or being replaced while the user signs in again: still theirs, needs them.
        // Without connected_at it was disconnected or never finished signing in.
        for status in [
            ConnectorStatus::Failed,
            ConnectorStatus::Expired,
            ConnectorStatus::Revoked,
            ConnectorStatus::Pending,
            ConnectorStatus::AwaitingConfirmation,
        ] {
            assert_eq!(broker_connection_state(&status, signed_in), NeedsReconnect);
            assert_eq!(broker_connection_state(&status, None), NotConnected);
        }
    }

    #[test]
    fn public_connection_never_serializes_credentials() {
        let row = connectors::Model {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            connector_key: "gmail".into(),
            catalog_version: "1.0.0".into(),
            server_id: None,
            status: ConnectorStatus::Connected,
            encrypted_grant: Some("SECRET".into()),
            authorization_url: Some("SECRET_URL".into()),
            mcp_url: None,
            scopes: json!([]),
            expires_at: None,
            connected_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let encoded = serde_json::to_string(&public(row)).unwrap();
        assert!(!encoded.contains("SECRET"));
        assert!(!encoded.contains("grant"));
        assert!(!encoded.contains("user_id"));
    }

    #[test]
    fn completion_payload_uses_only_snake_case_and_rejects_extra_fields() {
        assert!(
            serde_json::from_value::<CompleteConnectorRequest>(
                json!({"confirmation_code":"a".repeat(64)})
            )
            .is_ok()
        );
        assert!(
            serde_json::from_value::<CompleteConnectorRequest>(
                json!({"confirmationCode":"a".repeat(64)})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<CompleteConnectorRequest>(
                json!({"confirmation_code":"a".repeat(64),"user_id":Uuid::new_v4()})
            )
            .is_err()
        );
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn removing_a_connector_ends_only_its_own_sign_ins() {
        use crate::services::{
            department_helpers::tests::security_test_settings, mcp_plugin_helpers::delete_server,
            test_database::FreshDatabase,
        };
        use sea_orm::{EntityTrait, IntoActiveModel};

        let fresh = FreshDatabase::create().await;
        let [user, slack, gmail, removed, kept, old, catalog] =
            std::array::from_fn(|_| Uuid::new_v4());
        fresh
            .db
            .execute_unprepared(&format!(
                r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES ('{user}', 'active', 'member@example.invalid', true, false, now(), now(), now());
                   INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", url, enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                     VALUES ('{slack}', 'Slack', 'http', '{{"oauth_broker":{{}}}}', 'https://slack.example', true, 1, 'all_users', now(), now()),
                            ('{gmail}', 'Gmail', 'http', '{{"oauth_broker":{{}}}}', 'https://gmail.example', true, 1, 'all_users', now(), now());"#
            ))
            .await
            .expect("fixture");
        let state = crate::state::AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        let native = NativeBrokerIdentity {
            plugin_id: "slack".into(),
            plugin_version: "1.2.0".into(),
            distribution_version: "1.0".into(),
            manifest_sha256: "a".repeat(64),
        };
        for (id, key, server, native) in [
            (removed, "slack", Some(slack), Some(&native)),
            (kept, "gmail", Some(gmail), Some(&native)),
            (old, "jira", None, Some(&native)),
            (catalog, "notion", None, None),
        ] {
            connectors::Model {
                id,
                user_id: user,
                connector_key: key.into(),
                catalog_version: "1.2.0".into(),
                server_id: server,
                status: ConnectorStatus::Connected,
                encrypted_grant: Some(sealed_grant(&state, native).unwrap()),
                authorization_url: None,
                mcp_url: Some("https://vendor.example".into()),
                scopes: json!([]),
                expires_at: None,
                connected_at: Some(Utc::now()),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
            .into_active_model()
            .insert(&fresh.db)
            .await
            .unwrap();
        }

        delete_server(&state, slack, user).await.unwrap();
        let row = owned(&state, user, removed).await.unwrap();
        assert_eq!(
            (row.server_id, &row.status),
            (None, &ConnectorStatus::Revoked)
        );
        assert!(row.connected_at.is_none() && row.encrypted_grant.is_some());
        assert!(connector_removed(&state, &row));
        assert_eq!(ids(abandoned_connections(&state).await.unwrap()), [removed]);

        release_orphaned_connections(&state).await.unwrap();
        assert_eq!(
            ids(abandoned_connections(&state).await.unwrap()),
            [removed, old]
        );
        for id in [kept, catalog] {
            let row = owned(&state, user, id).await.unwrap();
            assert_eq!(row.status, ConnectorStatus::Connected);
            assert!(row.connected_at.is_some() && !connector_removed(&state, &row));
        }
        assert_eq!(
            connectors::Entity::find().count(&fresh.db).await.unwrap(),
            4
        );
        fresh.remove().await;
    }

    fn ids(rows: Vec<connectors::Model>) -> Vec<Uuid> {
        rows.into_iter().map(|row| row.id).collect()
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn connector_migration_round_trip() {
        use migration::MigratorTrait;
        let fresh = crate::services::test_database::FreshDatabase::create().await;
        let db = &fresh.db;
        let migrations = migration::Migrator::migrations();
        let creates_connectors = migrations
            .iter()
            .position(|migration| migration.name() == "m20261028_000001_create_connectors")
            .expect("the connectors migration stays registered");
        let through_connectors = (migrations.len() - creates_connectors) as u32;
        migration::Migrator::down(db, Some(through_connectors))
            .await
            .unwrap();
        assert!(connectors::Entity::find().all(db).await.is_err());
        assert!(
            crate::models::user_connector_preferences::Entity::find()
                .all(db)
                .await
                .is_err()
        );
        migration::Migrator::up(db, None).await.unwrap();
        assert!(connectors::Entity::find().all(db).await.unwrap().is_empty());
        assert!(
            crate::models::user_connector_preferences::Entity::find()
                .all(db)
                .await
                .unwrap()
                .is_empty()
        );
        fresh.remove().await;
    }
}
