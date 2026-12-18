// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QuerySelect, Set, TransactionTrait,
};
use serde_json::json;
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::mcp::McpSyncResult,
    models::{mcp_servers, mcp_tools},
    services::{mcp_helpers::set_tool_details, mcp_tools::sanitize_tool_name},
};

fn db_error(error: sea_orm::DbErr) -> AuthError {
    eprintln!("mcp tool sync error: {error}");
    AuthError::DbTimeout
}

// An admin's switch survives a sync. Only a tool that an earlier sync switched off, because the
// server had stopped offering it, is switched back on when the server offers it again.
pub async fn store_offered_tools(
    db: &DatabaseConnection,
    server_id: Uuid,
    offered: Vec<rmcp::model::Tool>,
) -> Result<McpSyncResult, AuthError> {
    let now = Utc::now();
    let txn = db.begin().await.map_err(db_error)?;
    let server = mcp_servers::Entity::find_by_id(server_id)
        .lock_exclusive()
        .one(&txn)
        .await
        .map_err(db_error)?
        .ok_or(AuthError::ResourceNotFound)?;
    let mut stored: HashMap<String, mcp_tools::Model> = mcp_tools::Entity::find()
        .filter(mcp_tools::Column::ServerId.eq(server_id))
        .all(&txn)
        .await
        .map_err(db_error)?
        .into_iter()
        .map(|tool| (tool.original_name.clone(), tool))
        .collect();
    let mut seen = HashSet::new();
    let (mut added, mut updated, mut removed) = (0, 0, 0);

    for tool in offered {
        let original_name = tool.name.to_string();
        if !seen.insert(original_name.clone()) {
            continue;
        }
        let input_schema = serde_json::to_value(&tool.input_schema).unwrap_or_else(|_| json!({}));
        let existing = stored.remove(&original_name);
        let is_new = existing.is_none();
        let mut model = match existing {
            Some(existing) => {
                let returned = existing.withdrawn_at.is_some();
                let mut model: mcp_tools::ActiveModel = existing.into();
                if returned {
                    model.enabled = Set(true);
                    model.withdrawn_at = Set(None);
                }
                model
            }
            None => mcp_tools::ActiveModel {
                id: Set(Uuid::new_v4()),
                server_id: Set(server_id),
                server_name: Set(server.name.clone()),
                original_name: Set(original_name),
                enabled: Set(true),
                inherit_access_from_server: Set(true),
                created_at: Set(now),
                ..Default::default()
            },
        };
        model.name = Set(sanitize_tool_name(tool.name.as_ref()));
        model.description = Set(tool.description.as_ref().map(|text| text.to_string()));
        model.parameters = Set(input_schema.clone());
        model.input_schema = Set(input_schema);
        set_tool_details(&mut model, &tool);
        model.last_synced_at = Set(Some(now));
        model.updated_at = Set(now);
        if is_new {
            model.insert(&txn).await.map_err(db_error)?;
            added += 1;
        } else {
            model.update(&txn).await.map_err(db_error)?;
            updated += 1;
        }
    }

    for tool in stored.into_values() {
        let was_enabled = tool.enabled;
        let mut model: mcp_tools::ActiveModel = tool.into();
        if was_enabled {
            removed += 1;
            model.enabled = Set(false);
            model.withdrawn_at = Set(Some(now));
        }
        model.last_synced_at = Set(Some(now));
        model.updated_at = Set(now);
        model.update(&txn).await.map_err(db_error)?;
    }

    let total = mcp_tools::Entity::find()
        .filter(mcp_tools::Column::ServerId.eq(server_id))
        .filter(mcp_tools::Column::Enabled.eq(true))
        .count(&txn)
        .await
        .map_err(db_error)? as i32;
    let mut server: mcp_servers::ActiveModel = server.into();
    server.tool_count = Set(total);
    server.last_synced_at = Set(Some(now));
    server.status = Set(Some("connected".into()));
    server.status_message = Set(None);
    server.last_connected_at = Set(Some(now));
    server.update(&txn).await.map_err(db_error)?;
    txn.commit().await.map_err(db_error)?;

    Ok(McpSyncResult {
        success: true,
        tools_added: Some(added),
        tools_updated: Some(updated),
        tools_removed: Some(removed),
        total_tools: Some(total),
        synced_at: Some(now),
        error: None,
    })
}
