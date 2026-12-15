// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect, QueryTrait, Select,
    sea_query::SelectStatement,
};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    models::{departments, mcp_connections, users},
    services::{
        authorization::{AuthorizationService, PermissionScopeMode},
        me_helpers::scope_condition,
        permission_grants::{DepartmentScope, PermissionGrants},
    },
};

// Which departments a read permission reaches, for lists that a department admin may open but
// must only see their own part of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibleDepartments {
    All,
    Within(HashSet<Uuid>),
}

impl VisibleDepartments {
    pub async fn load(
        db: &DatabaseConnection,
        actor_id: Uuid,
        permission: &str,
        resource_id: Option<Uuid>,
    ) -> Result<Self, AuthError> {
        AuthorizationService::new(db)
            .ensure_permission(
                actor_id,
                permission,
                None,
                PermissionScopeMode::AllowAnyScope,
                resource_id,
            )
            .await?;
        let grants = PermissionGrants::load(db, actor_id).await?;
        if grants.holds(permission, DepartmentScope::OrgWide) {
            return Ok(Self::All);
        }
        let paths: Vec<String> = grants
            .effective()
            .filter(|(held, _)| *held == permission)
            .filter_map(|(_, scope)| match scope {
                DepartmentScope::Department(path) => Some(path.to_string()),
                DepartmentScope::OrgWide => None,
            })
            .collect();
        if paths.is_empty() {
            return Ok(Self::Within(HashSet::new()));
        }
        let ids = departments::Entity::find()
            .select_only()
            .column(departments::Column::Id)
            .filter(scope_condition(&paths))
            .into_tuple::<Uuid>()
            .all(db)
            .await
            .map_err(|e| {
                eprintln!("visible departments lookup error: {e}");
                AuthError::DbTimeout
            })?;
        Ok(Self::Within(ids.into_iter().collect()))
    }

    pub fn limit_users(&self, select: Select<users::Entity>) -> Select<users::Entity> {
        match self {
            Self::All => select,
            Self::Within(ids) => {
                select.filter(users::Column::DepartmentId.is_in(ids.iter().copied()))
            }
        }
    }

    pub fn limit_connections(
        &self,
        select: Select<mcp_connections::Entity>,
    ) -> Select<mcp_connections::Entity> {
        match self.member_ids() {
            None => select,
            Some(members) => select.filter(mcp_connections::Column::UserId.in_subquery(members)),
        }
    }

    pub fn member_ids(&self) -> Option<SelectStatement> {
        match self {
            Self::All => None,
            Self::Within(_) => Some(
                self.limit_users(users::Entity::find())
                    .select_only()
                    .column(users::Column::Id)
                    .into_query(),
            ),
        }
    }
}
