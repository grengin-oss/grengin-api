// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::Utc;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

use crate::{
    dto::connector_console::ConnectorConnectionState,
    error::AppError,
    models::{connectors, mcp_connections, mcp_servers},
    services::{
        connector_console_helpers::{catalog_connection_state, integration_metadata},
        connectors_helpers::{broker_connection_state, mark_reconnect_required},
        mcp_helpers::{forget_rejected_access_token, resolve_issued_token},
    },
    state::SharedState,
};

pub const RECONNECT_REQUIRED: &str = "connector reconnect_required";
pub const TOKEN_UNAVAILABLE: &str = "oauth token endpoint unreachable; try again";

// Which sign-in issued a token, so a later failure only ever touches that sign-in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenSource {
    Broker(Uuid),
    Direct,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssuedToken {
    pub secret: String,
    pub source: TokenSource,
}

impl IssuedToken {
    pub fn broker(connection: Uuid, secret: String) -> Self {
        Self {
            secret,
            source: TokenSource::Broker(connection),
        }
    }

    pub fn direct(secret: &str) -> Self {
        Self {
            secret: secret.to_owned(),
            source: TokenSource::Direct,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum UserToken {
    Ready(IssuedToken),
    // Never connected, disconnected, or a sign-in that has not finished.
    Missing,
    // The user signed in before and must sign in again.
    ReconnectRequired,
    // A network error or provider outage; the stored sign-in is kept.
    Unavailable,
}

impl UserToken {
    pub fn issued(&self) -> Option<&IssuedToken> {
        match self {
            Self::Ready(issued) => Some(issued),
            _ => None,
        }
    }
}

fn database_error(error: sea_orm::DbErr) -> AppError {
    eprintln!("connector sign-in state database error: {error}");
    AppError::DbTimeout
}

pub async fn user_token(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
    client_url: Option<&str>,
) -> UserToken {
    match resolve_issued_token(state, user, server, client_url).await {
        Ok(Some(issued)) => UserToken::Ready(issued),
        Ok(None) => match stored_connection_state(state, user, server).await {
            Ok(ConnectorConnectionState::NeedsReconnect) => UserToken::ReconnectRequired,
            Ok(_) => UserToken::Missing,
            Err(_) => UserToken::Unavailable,
        },
        Err(error) => {
            eprintln!("mcp oauth token error: {error:?}");
            UserToken::Unavailable
        }
    }
}

// The same state the chat Tools list shows, so chat and the list always agree.
pub async fn stored_connection_state(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
) -> Result<ConnectorConnectionState, AppError> {
    let Some(server) = mcp_servers::Entity::find_by_id(server)
        .one(&state.database)
        .await
        .map_err(database_error)?
    else {
        return Ok(ConnectorConnectionState::Unavailable);
    };
    let broker = connectors::Entity::find()
        .filter(connectors::Column::UserId.eq(user))
        .filter(connectors::Column::ServerId.eq(server.id))
        .one(&state.database)
        .await
        .map_err(database_error)?
        .map(|row| broker_connection_state(&row.status, row.connected_at));
    let connection = mcp_connections::Entity::find()
        .filter(mcp_connections::Column::UserId.eq(user))
        .filter(mcp_connections::Column::ServerId.eq(server.id))
        .one(&state.database)
        .await
        .map_err(database_error)?;
    Ok(catalog_connection_state(
        &server,
        &integration_metadata(&server),
        connection.as_ref(),
        broker,
        Utc::now(),
    ))
}

// The provider refused a token it issued: the user revoked access or the grant ended. A broker
// connection cannot renew on request, so it needs a new sign-in; a direct OAuth connection with a
// refresh token renews on its next use. Only the sign-in that issued the token is changed.
pub async fn record_sign_in_rejected(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
    rejected: &IssuedToken,
) -> Result<ConnectorConnectionState, AppError> {
    match rejected.source {
        TokenSource::Broker(connection) => mark_reconnect_required(state, user, connection).await?,
        TokenSource::Direct => {
            forget_rejected_access_token(state, user, server, &rejected.secret).await?
        }
    }
    stored_connection_state(state, user, server).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::connector_tool_summary::result_summary;
    use serde_json::json;

    #[test]
    fn only_a_ready_token_is_sent_to_the_connector() {
        let connection = Uuid::new_v4();
        let ready = UserToken::Ready(IssuedToken::broker(connection, "t".into()));
        assert_eq!(
            ready
                .issued()
                .map(|issued| (&issued.secret[..], &issued.source)),
            Some(("t", &TokenSource::Broker(connection)))
        );
        assert_eq!(IssuedToken::direct("d").source, TokenSource::Direct);
        for outcome in [
            UserToken::Missing,
            UserToken::ReconnectRequired,
            UserToken::Unavailable,
        ] {
            assert!(outcome.issued().is_none());
        }
    }

    #[test]
    fn reconnect_and_outage_errors_read_differently_in_the_browser() {
        let summary = |error: &str| result_summary(&json!({"error":error,"is_error":true}), true);
        assert_eq!(summary(RECONNECT_REQUIRED).text, "Sign-in required");
        assert_eq!(
            summary(TOKEN_UNAVAILABLE).text,
            "Connector unavailable, try again"
        );
    }
}
