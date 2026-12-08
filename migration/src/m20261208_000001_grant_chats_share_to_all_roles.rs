// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;
use uuid::Uuid;

#[derive(DeriveMigrationName)]
pub struct Migration;

// chats:share was granted only to "User", but the bootstrapped owner holds only "Super Admin",
// so every built-in role gets it: sharing one's own chat is not an administrative capability.
const ROLES: [&str; 6] = [
    "Super Admin",
    "IT Admin",
    "HR Admin",
    "Finance Admin",
    "Department Admin",
    "Observer",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let Some(permission_id) = share_permission_id(manager).await? else {
            return Ok(());
        };
        let role_ids = role_ids(manager).await?;
        if role_ids.is_empty() {
            return Ok(());
        }
        let mut insert = Query::insert();
        insert
            .into_table(RolePermissions::Table)
            .columns([RolePermissions::RoleId, RolePermissions::PermissionId])
            .on_conflict(
                OnConflict::columns([RolePermissions::RoleId, RolePermissions::PermissionId])
                    .do_nothing()
                    .to_owned(),
            );
        for role_id in &role_ids {
            insert.values_panic([(*role_id).into(), permission_id.into()]);
        }
        manager.exec_stmt(insert).await?;
        clear_effective_permissions(manager).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let Some(permission_id) = share_permission_id(manager).await? else {
            return Ok(());
        };
        let role_ids = role_ids(manager).await?;
        if role_ids.is_empty() {
            return Ok(());
        }
        manager
            .exec_stmt(
                Query::delete()
                    .from_table(RolePermissions::Table)
                    .and_where(Expr::col(RolePermissions::RoleId).is_in(role_ids))
                    .and_where(Expr::col(RolePermissions::PermissionId).eq(permission_id))
                    .to_owned(),
            )
            .await?;
        clear_effective_permissions(manager).await
    }
}

async fn share_permission_id(manager: &SchemaManager<'_>) -> Result<Option<Uuid>, DbErr> {
    let stmt = Query::select()
        .column(Permissions::Id)
        .from(Permissions::Table)
        .and_where(Expr::col(Permissions::Domain).eq("chats"))
        .and_where(Expr::col(Permissions::Action).eq("share"))
        .to_owned();
    let row = manager
        .get_connection()
        .query_one(manager.get_database_backend().build(&stmt))
        .await?;
    row.map(|row| row.try_get("", "id")).transpose()
}

async fn role_ids(manager: &SchemaManager<'_>) -> Result<Vec<Uuid>, DbErr> {
    let stmt = Query::select()
        .column(Roles::Id)
        .from(Roles::Table)
        .and_where(Expr::col(Roles::Name).is_in(ROLES))
        .to_owned();
    manager
        .get_connection()
        .query_all(manager.get_database_backend().build(&stmt))
        .await?
        .iter()
        .map(|row| row.try_get("", "id"))
        .collect()
}

// GET /me rebuilds a missing snapshot, so clearing it makes the new grant visible to the web app.
async fn clear_effective_permissions(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .exec_stmt(
            Query::update()
                .table(Users::Table)
                .value(Users::EffectivePermissions, Expr::cust("NULL"))
                .to_owned(),
        )
        .await
}

#[derive(DeriveIden)]
enum Permissions {
    #[sea_orm(iden = "permissions")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
    #[sea_orm(iden = "domain")]
    Domain,
    #[sea_orm(iden = "action")]
    Action,
}

#[derive(DeriveIden)]
enum Roles {
    #[sea_orm(iden = "roles")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
    #[sea_orm(iden = "name")]
    Name,
}

#[derive(DeriveIden)]
enum RolePermissions {
    #[sea_orm(iden = "role_permissions")]
    Table,
    #[sea_orm(iden = "roleId")]
    RoleId,
    #[sea_orm(iden = "permissionId")]
    PermissionId,
}

#[derive(DeriveIden)]
enum Users {
    #[sea_orm(iden = "users")]
    Table,
    #[sea_orm(iden = "effectivePermissions")]
    EffectivePermissions,
}
