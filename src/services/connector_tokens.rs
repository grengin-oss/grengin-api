// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::fmt;

use chrono::Utc;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use uuid::Uuid;

use crate::{
    dto::{chat_stream::ToolCallState, connector_console::ConnectorConnectionState},
    error::AppError,
    models::{connectors, mcp_connections, mcp_servers},
    services::{
        connector_console_helpers::{catalog_connection_state, integration_metadata},
        connector_tool_summary::ToolFailure,
        connectors_helpers::broker_connection_state,
        mcp_client::McpClientError,
        mcp_helpers::{forget_rejected_access_token, resolve_issued_token},
    },
    state::SharedState,
};

// Why a connector call had no usable token. The text carries the markers the tool summary reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenProblem {
    ReconnectRequired,
    Unavailable,
}

impl fmt::Display for TokenProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ReconnectRequired => "connector reconnect_required",
            Self::Unavailable => "oauth token endpoint unreachable; try again",
        })
    }
}

impl TokenProblem {
    fn failure(self) -> ToolFailure {
        let state = match self {
            Self::ReconnectRequired => ToolCallState::NeedsInput,
            Self::Unavailable => ToolCallState::Unreachable,
        };
        ToolFailure::new(self.to_string(), state)
    }
}

pub fn reconnect_failure() -> ToolFailure {
    TokenProblem::ReconnectRequired.failure()
}

pub fn unavailable_failure() -> ToolFailure {
    TokenProblem::Unavailable.failure()
}

pub fn needs_reconnect(failure: &ToolFailure) -> bool {
    failure.error == TokenProblem::ReconnectRequired.to_string()
}

// Which sign-in issued a token, so a later failure only ever touches that sign-in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenSource {
    Broker,
    Direct,
}

#[derive(Clone, PartialEq, Eq)]
pub struct IssuedToken {
    pub secret: String,
    pub source: TokenSource,
}

impl std::fmt::Debug for IssuedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedToken")
            .field("secret", &"<redacted>")
            .field("source", &self.source)
            .finish()
    }
}

impl IssuedToken {
    pub fn broker(secret: String) -> Self {
        Self {
            secret,
            source: TokenSource::Broker,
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
        // Only an outage keeps the stored sign-in and asks the user to try again; anything else
        // (a changed server, a refused connection) falls back to the sign-in prompt.
        Err(error @ (AppError::ServiceTemporarilyUnavailable | AppError::DbTimeout)) => {
            eprintln!("mcp oauth token error: {error:?}");
            UserToken::Unavailable
        }
        Err(error) => {
            eprintln!("mcp oauth token error: {error:?}");
            UserToken::Missing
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

// The provider refused a token it issued. A direct sign-in that cannot renew needs the user at
// once; one that can renews on its next use. A broker connection's 401 proves nothing on its own:
// the broker's next refresh asks the provider and reports a revoked grant as reconnect_required.
// Only the sign-in that issued the token is ever changed.
pub async fn sign_in_rejected(
    state: &SharedState,
    user: Uuid,
    server: Uuid,
    rejected: Option<&IssuedToken>,
) -> ToolFailure {
    let recorded = match rejected {
        Some(issued) if issued.source == TokenSource::Direct => {
            match forget_rejected_access_token(state, user, server, &issued.secret).await {
                Ok(()) => stored_connection_state(state, user, server).await,
                Err(error) => Err(error),
            }
        }
        _ => Ok(ConnectorConnectionState::Connected),
    };
    match recorded {
        Ok(ConnectorConnectionState::NeedsReconnect) => reconnect_failure(),
        Ok(_) => ToolFailure::from(McpClientError::SignInRejected),
        Err(error) => {
            eprintln!("mcp rejected sign-in update error: {error:?}");
            ToolFailure::from(McpClientError::SignInRejected)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::connector_tool_summary::result_summary;
    use serde_json::json;

    #[test]
    fn only_a_ready_token_is_sent_to_the_connector() {
        let ready = UserToken::Ready(IssuedToken::broker("t".into()));
        assert_eq!(
            ready
                .issued()
                .map(|issued| (&issued.secret[..], &issued.source)),
            Some(("t", &TokenSource::Broker))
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

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_401_on_a_broker_sign_in_leaves_it_working_until_the_broker_says_otherwise() {
        use crate::{
            services::{
                department_helpers::tests::security_test_settings, test_database::FreshDatabase,
            },
            state::AppState,
        };
        use sea_orm::ConnectionTrait;

        let fresh = FreshDatabase::create().await;
        let [user, server, connection] = std::array::from_fn(|_| Uuid::new_v4());
        fresh
            .db
            .execute_unprepared(&format!(
                r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES ('{user}', 'active', 'member@example.invalid', true, false, now(), now(), now());
                   INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", url, enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                     VALUES ('{server}', 'Gmail', 'http', '{{"oauth_broker":{{}}}}', 'https://gmail.example', true, 1, 'all_users', now(), now());
                   INSERT INTO connectors (id, "userId", "connectorKey", "catalogVersion", "serverId", status, scopes, "connectedAt", "createdAt", "updatedAt")
                     VALUES ('{connection}', '{user}', 'gmail', '1.0.0', '{server}', 'connected', '[]'::jsonb, now(), now(), now());"#
            ))
            .await
            .expect("fixture");
        let state = AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        let failure = sign_in_rejected(
            &state,
            user,
            server,
            Some(&IssuedToken::broker("refused".into())),
        )
        .await;
        assert!(!needs_reconnect(&failure));
        assert_eq!(failure.state, ToolCallState::AppError);
        let status = connectors::Entity::find_by_id(connection)
            .one(&fresh.db)
            .await
            .expect("lookup")
            .expect("connection kept")
            .status;
        assert_eq!(status, connectors::ConnectorStatus::Connected);
        fresh.remove().await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_failed_broker_sign_in_without_its_grant_asks_for_a_reconnect() {
        use crate::{
            services::{
                department_helpers::tests::security_test_settings, test_database::FreshDatabase,
            },
            state::AppState,
        };
        use sea_orm::ConnectionTrait;

        let fresh = FreshDatabase::create().await;
        let [user, server, connection] = std::array::from_fn(|_| Uuid::new_v4());
        fresh
            .db
            .execute_unprepared(&format!(
                r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES ('{user}', 'active', 'member@example.invalid', true, false, now(), now(), now());
                   INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", url, enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                     VALUES ('{server}', 'Gmail', 'http', '{{"oauth_broker":{{}}}}', 'https://gmail.example', true, 1, 'all_users', now(), now());
                   INSERT INTO connectors (id, "userId", "connectorKey", "catalogVersion", "serverId", status, scopes, "connectedAt", "createdAt", "updatedAt")
                     VALUES ('{connection}', '{user}', 'gmail', '1.0.0', '{server}', 'failed', '[]'::jsonb, now(), now(), now());"#
            ))
            .await
            .expect("fixture");
        let state = AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        assert!(matches!(
            user_token(&state, user, server, Some("https://gmail.example")).await,
            UserToken::ReconnectRequired
        ));
        fresh.remove().await;
    }

    #[test]
    fn reconnect_and_outage_errors_read_differently_in_the_browser() {
        let summary = |failure: ToolFailure| {
            result_summary(&json!({"error":failure.error,"is_error":true}), true)
        };
        assert_eq!(summary(reconnect_failure()).text, "Sign-in required");
        assert_eq!(
            summary(unavailable_failure()).text,
            "Connector unavailable, try again"
        );
        assert!(needs_reconnect(&reconnect_failure()));
        assert!(!needs_reconnect(&unavailable_failure()));
        assert_eq!(reconnect_failure().state, ToolCallState::NeedsInput);
        assert_eq!(unavailable_failure().state, ToolCallState::Unreachable);
    }
}
