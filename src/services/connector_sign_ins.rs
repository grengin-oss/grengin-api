// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect, QueryTrait,
    sea_query::{Expr, SelectStatement},
};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    models::{
        connectors, mcp_connections, mcp_servers,
        users::{self, UserStatus},
    },
    services::visible_departments::VisibleDepartments,
};

// These sign-ins are stored in `connectors`, not `mcp_connections`. Their expiry is the current
// access token's: the broker renews it and reports `expired` in the status when it can't.
pub fn signs_in_through_broker(server: &mcp_servers::Model) -> bool {
    ["grengin_connector_key", "oauth_broker"]
        .iter()
        .any(|key| server.connection_config.get(key).is_some())
}

// How many active people the viewer can see are signed in to each connector. The connector list,
// its detail and the console all read this, so they can't disagree.
pub struct SignIns(HashMap<Uuid, u64>);

impl SignIns {
    pub async fn load(
        db: &DatabaseConnection,
        servers: &[mcp_servers::Model],
        visible: &VisibleDepartments,
        now: DateTime<Utc>,
    ) -> Result<Self, AuthError> {
        let (brokered, direct): (Vec<_>, Vec<_>) = servers
            .iter()
            .partition(|server| signs_in_through_broker(server));
        let people = visible
            .limit_users(users::Entity::find())
            .filter(users::Column::Status.eq(UserStatus::Active))
            .select_only()
            .column(users::Column::Id)
            .into_query();
        let mut counts = Self::direct(db, &ids(direct), people.clone(), now).await?;
        counts.extend(Self::brokered(db, &ids(brokered), people).await?);
        Ok(Self(counts.into_iter().collect()))
    }

    async fn brokered(
        db: &DatabaseConnection,
        servers: &[Uuid],
        people: SelectStatement,
    ) -> Result<Vec<(Uuid, u64)>, AuthError> {
        if servers.is_empty() {
            return Ok(Vec::new());
        }
        let rows = connectors::Entity::find()
            .select_only()
            .column(connectors::Column::ServerId)
            .column_as(
                Expr::col(connectors::Column::UserId).count_distinct(),
                "people",
            )
            .filter(connectors::Column::ServerId.is_in(servers.iter().copied()))
            .filter(connectors::Column::Status.eq(connectors::ConnectorStatus::Connected))
            .filter(connectors::Column::UserId.in_subquery(people))
            .group_by(connectors::Column::ServerId)
            .into_tuple::<(Uuid, i64)>()
            .all(db)
            .await
            .map_err(lookup_error)?;
        Ok(counted(rows))
    }

    async fn direct(
        db: &DatabaseConnection,
        servers: &[Uuid],
        people: SelectStatement,
        now: DateTime<Utc>,
    ) -> Result<Vec<(Uuid, u64)>, AuthError> {
        if servers.is_empty() {
            return Ok(Vec::new());
        }
        let rows = mcp_connections::Entity::find()
            .select_only()
            .column(mcp_connections::Column::ServerId)
            .column_as(
                Expr::col(mcp_connections::Column::UserId).count_distinct(),
                "people",
            )
            .filter(mcp_connections::Column::ServerId.is_in(servers.iter().copied()))
            .filter(mcp_connections::Column::Connected.eq(true))
            .filter(mcp_connections::Column::AccessToken.ne(""))
            .filter(
                Condition::any()
                    .add(mcp_connections::Column::ExpiresAt.is_null())
                    .add(mcp_connections::Column::ExpiresAt.gt(now))
                    .add(mcp_connections::Column::RefreshToken.ne("")),
            )
            .filter(mcp_connections::Column::UserId.in_subquery(people))
            .group_by(mcp_connections::Column::ServerId)
            .into_tuple::<(Uuid, i64)>()
            .all(db)
            .await
            .map_err(lookup_error)?;
        Ok(counted(rows))
    }

    pub fn people(&self, server: Uuid) -> u64 {
        self.0.get(&server).copied().unwrap_or(0)
    }

    pub fn connected(&self, server: &mcp_servers::Model) -> bool {
        match server.transport_type {
            mcp_servers::McpTransportType::Stdio => server.status.as_deref() == Some("connected"),
            mcp_servers::McpTransportType::Http
            | mcp_servers::McpTransportType::Sse
            | mcp_servers::McpTransportType::Websocket => self.people(server.id) > 0,
        }
    }
}

fn ids(servers: Vec<&mcp_servers::Model>) -> Vec<Uuid> {
    servers.into_iter().map(|server| server.id).collect()
}

fn counted(rows: Vec<(Uuid, i64)>) -> Vec<(Uuid, u64)> {
    rows.into_iter()
        .map(|(server, people)| (server, people.max(0) as u64))
        .collect()
}

fn lookup_error(e: sea_orm::DbErr) -> AuthError {
    eprintln!("connector sign-ins lookup error: {e}");
    AuthError::DbTimeout
}
