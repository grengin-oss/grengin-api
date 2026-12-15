// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;
use uuid::Uuid;

#[derive(DeriveMigrationName)]
pub struct Migration;

// Department Admin is always assigned to a department, and a permission that isn't scopeable
// grants nothing there, so the grant needs the scopeable flag as well.
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let Some(permission_id) = view_permission_id(manager).await? else {
            return Ok(());
        };
        set_scopeable(manager, permission_id, true).await?;
        if let Some(role_id) = department_admin_role_id(manager).await? {
            manager
                .exec_stmt(
                    Query::insert()
                        .into_table(RolePermissions::Table)
                        .columns([RolePermissions::RoleId, RolePermissions::PermissionId])
                        .values_panic([role_id.into(), permission_id.into()])
                        .on_conflict(
                            OnConflict::columns([
                                RolePermissions::RoleId,
                                RolePermissions::PermissionId,
                            ])
                            .do_nothing()
                            .to_owned(),
                        )
                        .to_owned(),
                )
                .await?;
        }
        clear_effective_permissions(manager).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let Some(permission_id) = view_permission_id(manager).await? else {
            return Ok(());
        };
        if let Some(role_id) = department_admin_role_id(manager).await? {
            manager
                .exec_stmt(
                    Query::delete()
                        .from_table(RolePermissions::Table)
                        .and_where(Expr::col(RolePermissions::RoleId).eq(role_id))
                        .and_where(Expr::col(RolePermissions::PermissionId).eq(permission_id))
                        .to_owned(),
                )
                .await?;
        }
        set_scopeable(manager, permission_id, false).await?;
        clear_effective_permissions(manager).await
    }
}

async fn view_permission_id(manager: &SchemaManager<'_>) -> Result<Option<Uuid>, DbErr> {
    let stmt = Query::select()
        .column(Permissions::Id)
        .from(Permissions::Table)
        .and_where(Expr::col(Permissions::Domain).eq("mcp_servers"))
        .and_where(Expr::col(Permissions::Action).eq("view"))
        .to_owned();
    let row = manager
        .get_connection()
        .query_one(manager.get_database_backend().build(&stmt))
        .await?;
    row.map(|row| row.try_get("", "id")).transpose()
}

async fn department_admin_role_id(manager: &SchemaManager<'_>) -> Result<Option<Uuid>, DbErr> {
    let stmt = Query::select()
        .column(Roles::Id)
        .from(Roles::Table)
        .and_where(Expr::col(Roles::Name).eq("Department Admin"))
        .to_owned();
    let row = manager
        .get_connection()
        .query_one(manager.get_database_backend().build(&stmt))
        .await?;
    row.map(|row| row.try_get("", "id")).transpose()
}

async fn set_scopeable(
    manager: &SchemaManager<'_>,
    permission_id: Uuid,
    scopeable: bool,
) -> Result<(), DbErr> {
    manager
        .exec_stmt(
            Query::update()
                .table(Permissions::Table)
                .value(Permissions::IsScopeable, scopeable)
                .and_where(Expr::col(Permissions::Id).eq(permission_id))
                .to_owned(),
        )
        .await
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
    #[sea_orm(iden = "isScopeable")]
    IsScopeable,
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
