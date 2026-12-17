// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use chrono::Utc;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Set, sea_query::OnConflict};
use uuid::Uuid;

use crate::{
    dto::{
        connector_console::ConnectorConnectionState,
        mcp::{McpChatPreference, McpChatPreferenceUpdate},
    },
    error::AppError,
    models::user_connector_preferences,
    services::{connector_tokens::stored_connection_state, mcp_catalog_helpers::listed_server},
    state::SharedState,
};

fn database_error(error: sea_orm::DbErr) -> AppError {
    eprintln!("connector chat preference database error: {error}");
    AppError::DbTimeout
}

// The chat Tools list holds working connectors and those that need the user to sign in again;
// never ones the user disconnected or never connected, nor unavailable ones.
pub fn in_chat_tools(state: ConnectorConnectionState) -> bool {
    matches!(
        state,
        ConnectorConnectionState::Connected | ConnectorConnectionState::NeedsReconnect
    )
}

pub async fn chat_preferences(
    state: &SharedState,
    user: Uuid,
) -> Result<HashMap<Uuid, bool>, AppError> {
    Ok(user_connector_preferences::Entity::find()
        .filter(user_connector_preferences::Column::UserId.eq(user))
        .all(&state.database)
        .await
        .map_err(database_error)?
        .into_iter()
        .map(|row| (row.server_id, row.enabled_in_chat))
        .collect())
}

pub async fn set_chat_preference(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
    request: McpChatPreferenceUpdate,
) -> Result<McpChatPreference, AppError> {
    let server = listed_server(state, user, server).await?;
    // Only what the Tools list shows: a choice saved before the first connection would stop it
    // from starting switched on.
    if !in_chat_tools(stored_connection_state(state, user, server.id).await?) {
        return Err(AppError::ResourceNotFound);
    }
    user_connector_preferences::Entity::insert(user_connector_preferences::ActiveModel {
        user_id: Set(user),
        server_id: Set(server.id),
        enabled_in_chat: Set(request.enabled_in_chat),
        updated_at: Set(Utc::now()),
    })
    .on_conflict(
        OnConflict::columns([
            user_connector_preferences::Column::UserId,
            user_connector_preferences::Column::ServerId,
        ])
        .update_columns([
            user_connector_preferences::Column::EnabledInChat,
            user_connector_preferences::Column::UpdatedAt,
        ])
        .to_owned(),
    )
    .exec_without_returning(&state.database)
    .await
    .map_err(database_error)?;
    Ok(McpChatPreference {
        server_id: server.id,
        enabled_in_chat: request.enabled_in_chat,
    })
}

// A disconnect forgets the choice, so the next connection starts switched on.
pub async fn clear_chat_preference<C: ConnectionTrait>(
    db: &C,
    user: Uuid,
    server: Uuid,
) -> Result<(), AppError> {
    user_connector_preferences::Entity::delete_many()
        .filter(user_connector_preferences::Column::UserId.eq(user))
        .filter(user_connector_preferences::Column::ServerId.eq(server))
        .exec(db)
        .await
        .map_err(database_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_working_and_needs_reconnect_connectors_are_chat_tools() {
        use ConnectorConnectionState::*;
        assert!(in_chat_tools(Connected));
        assert!(in_chat_tools(NeedsReconnect));
        assert!(!in_chat_tools(NotConnected));
        assert!(!in_chat_tools(Unavailable));
    }

    #[test]
    fn preference_updates_accept_only_the_switch() {
        let update: McpChatPreferenceUpdate =
            serde_json::from_str(r#"{"enabled_in_chat":false}"#).unwrap();
        assert!(!update.enabled_in_chat);
        assert!(
            serde_json::from_str::<McpChatPreferenceUpdate>(
                r#"{"enabled_in_chat":true,"server_id":"x"}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<McpChatPreferenceUpdate>("{}").is_err());
    }
}
