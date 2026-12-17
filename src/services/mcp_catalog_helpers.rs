// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use chrono::Utc;
use sea_orm::{ColumnTrait, DbErr, EntityTrait, QueryFilter, QueryOrder};
use uuid::Uuid;

use crate::{
    dto::mcp::{
        ListPublicMcpServersQuery, McpServerCatalogEntry, McpServerCatalogResponse, McpToolSummary,
    },
    error::AppError,
    models::{mcp_access_policies::McpPermission, mcp_connections, mcp_servers, mcp_tools},
    services::{
        connector_chat_tools::{chat_preferences, in_chat_tools},
        connector_console_helpers::{catalog_connection_state, integration_metadata},
        connectors_helpers::cached_mcp_statuses,
        mcp_tools::{McpListingAccess, resolve_listing_access},
    },
    state::SharedState,
};

fn database_error(error: DbErr) -> AppError {
    eprintln!("mcp catalog database error: {error}");
    AppError::DbTimeout
}

// Explicit per-tool grants keep a server usable even when the server default denies access.
fn listed(access: &McpListingAccess, server: Uuid) -> bool {
    access
        .server_access
        .get(&server)
        .is_some_and(|resolved| resolved.permission != McpPermission::Denied)
        || access.tools.iter().any(|tool| tool.server_id == server)
}

// A server the catalog lists for this user, by the same rule as the listing.
pub async fn listed_server(
    state: &SharedState,
    user_id: Uuid,
    server_id: Uuid,
) -> Result<mcp_servers::Model, AppError> {
    let server = mcp_servers::Entity::find_by_id(server_id)
        .filter(mcp_servers::Column::Enabled.eq(true))
        .one(&state.database)
        .await
        .map_err(database_error)?
        .ok_or(AppError::ResourceNotFound)?;
    let tools = mcp_tools::Entity::find()
        .filter(mcp_tools::Column::ServerId.eq(server_id))
        .filter(mcp_tools::Column::Enabled.eq(true))
        .all(&state.database)
        .await
        .map_err(database_error)?;
    let servers = [server];
    let access = resolve_listing_access(&state.database, user_id, &servers, tools).await?;
    let [server] = servers;
    listed(&access, server_id)
        .then_some(server)
        .ok_or(AppError::ResourceNotFound)
}

pub async fn list_catalog(
    state: &SharedState,
    user_id: Uuid,
    query: ListPublicMcpServersQuery,
) -> Result<McpServerCatalogResponse, AppError> {
    let mut finder = mcp_servers::Entity::find().filter(mcp_servers::Column::Enabled.eq(true));
    if let Some(transport_type) = query.transport_type {
        finder = finder.filter(mcp_servers::Column::TransportType.eq(transport_type));
    }
    let servers = finder
        .order_by_asc(mcp_servers::Column::Name)
        .order_by_asc(mcp_servers::Column::Id)
        .all(&state.database)
        .await
        .map_err(database_error)?;
    if servers.is_empty() {
        return Ok(McpServerCatalogResponse {
            servers: Vec::new(),
        });
    }
    let server_ids: Vec<_> = servers.iter().map(|server| server.id).collect();
    let tools = mcp_tools::Entity::find()
        .filter(mcp_tools::Column::ServerId.is_in(server_ids.clone()))
        .filter(mcp_tools::Column::Enabled.eq(true))
        .all(&state.database)
        .await
        .map_err(database_error)?;
    let access = resolve_listing_access(&state.database, user_id, &servers, tools).await?;
    let mut tools_by_server: HashMap<Uuid, Vec<McpToolSummary>> = HashMap::new();
    for tool in access.tools.iter() {
        tools_by_server
            .entry(tool.server_id)
            .or_default()
            .push(McpToolSummary {
                name: tool.name.clone(),
                description: tool.description.clone(),
            });
    }
    let allowed_servers: Vec<_> = servers
        .into_iter()
        .filter(|server| listed(&access, server.id))
        .collect();
    if allowed_servers.is_empty() {
        return Ok(McpServerCatalogResponse {
            servers: Vec::new(),
        });
    }
    let connections = mcp_connections::Entity::find()
        .filter(mcp_connections::Column::UserId.eq(user_id))
        .filter(mcp_connections::Column::ServerId.is_in(allowed_servers.iter().map(|s| s.id)))
        .all(&state.database)
        .await
        .map_err(database_error)?;
    let mut connections_by_server: HashMap<_, _> =
        connections.into_iter().map(|c| (c.server_id, c)).collect();
    let broker_statuses = cached_mcp_statuses(state, user_id).await?;
    let preferences = chat_preferences(state, user_id).await?;
    let now = Utc::now();
    let mut response = Vec::with_capacity(allowed_servers.len());
    for server in allowed_servers {
        let integration = integration_metadata(&server);
        let connection_state = catalog_connection_state(
            &server,
            &integration,
            connections_by_server.remove(&server.id).as_ref(),
            broker_statuses.get(&server.id).copied(),
            now,
        );
        let connected =
            connection_state == crate::dto::connector_console::ConnectorConnectionState::Connected;
        if query.connected.is_some_and(|filter| filter != connected)
            || (query.chat_tools == Some(true) && !in_chat_tools(connection_state))
        {
            continue;
        }
        let mut tools = tools_by_server.remove(&server.id).unwrap_or_default();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        response.push(McpServerCatalogEntry {
            id: server.id,
            name: server.name,
            description: server.description,
            transport_type: server.transport_type,
            icon: server.icon,
            tools,
            connected,
            integration,
            connection_state,
            enabled_in_chat: preferences.get(&server.id).copied().unwrap_or(true),
        });
    }
    Ok(McpServerCatalogResponse { servers: response })
}
