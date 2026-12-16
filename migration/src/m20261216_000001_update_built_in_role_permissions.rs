// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const ADDED: &[(&str, &[(&str, &str)])] = &[
    (
        "IT Admin",
        &[
            ("analytics", "view"),
            ("audit_logs", "view"),
            ("users", "view"),
            ("departments", "view"),
        ],
    ),
    ("HR Admin", &[("departments", "manage")]),
    ("Finance Admin", &[("users", "view")]),
    (
        "Observer",
        &[
            ("audit_logs", "view"),
            ("budget", "view"),
            ("ai_platform", "view"),
            ("mcp_servers", "view"),
            ("skills", "view"),
            ("sso_providers", "view"),
        ],
    ),
];

// Department admins add and remove team members, which needs departments:manage. This one also
// let them edit and deactivate people's accounts.
const REMOVED: &[(&str, &[(&str, &str)])] = &[("Department Admin", &[("users", "manage")])];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        grant(manager, ADDED).await?;
        revoke(manager, REMOVED).await?;
        clear_effective_permissions(manager).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        grant(manager, REMOVED).await?;
        revoke(manager, ADDED).await?;
        clear_effective_permissions(manager).await
    }
}

async fn grant(
    manager: &SchemaManager<'_>,
    changes: &[(&str, &[(&str, &str)])],
) -> Result<(), DbErr> {
    for (role, permissions) in changes {
        for (domain, action) in *permissions {
            let pair = Query::select()
                .column((Roles::Table, Roles::Id))
                .column((Permissions::Table, Permissions::Id))
                .from(Roles::Table)
                .from(Permissions::Table)
                .and_where(Expr::col((Roles::Table, Roles::Name)).eq(*role))
                .and_where(Expr::col((Roles::Table, Roles::IsSystem)).eq(true))
                .and_where(Expr::col((Permissions::Table, Permissions::Domain)).eq(*domain))
                .and_where(Expr::col((Permissions::Table, Permissions::Action)).eq(*action))
                .to_owned();
            let insert = Query::insert()
                .into_table(RolePermissions::Table)
                .columns([RolePermissions::RoleId, RolePermissions::PermissionId])
                .select_from(pair)
                .map_err(|e| DbErr::Migration(e.to_string()))?
                .on_conflict(
                    OnConflict::columns([RolePermissions::RoleId, RolePermissions::PermissionId])
                        .do_nothing()
                        .to_owned(),
                )
                .to_owned();
            manager.exec_stmt(insert).await?;
        }
    }
    Ok(())
}

async fn revoke(
    manager: &SchemaManager<'_>,
    changes: &[(&str, &[(&str, &str)])],
) -> Result<(), DbErr> {
    for (role, permissions) in changes {
        for (domain, action) in *permissions {
            manager
                .exec_stmt(
                    Query::delete()
                        .from_table(RolePermissions::Table)
                        .and_where(Expr::col(RolePermissions::RoleId).in_subquery(built_in([role])))
                        .and_where(
                            Expr::col(RolePermissions::PermissionId).in_subquery(
                                Query::select()
                                    .column(Permissions::Id)
                                    .from(Permissions::Table)
                                    .and_where(Expr::col(Permissions::Domain).eq(*domain))
                                    .and_where(Expr::col(Permissions::Action).eq(*action))
                                    .to_owned(),
                            ),
                        )
                        .to_owned(),
                )
                .await?;
        }
    }
    Ok(())
}

fn built_in<'a>(names: impl IntoIterator<Item = &'a &'a str>) -> SelectStatement {
    Query::select()
        .column(Roles::Id)
        .from(Roles::Table)
        .and_where(Expr::col(Roles::Name).is_in(names.into_iter().copied()))
        .and_where(Expr::col(Roles::IsSystem).eq(true))
        .to_owned()
}

// GET /me/permissions rebuilds a missing snapshot, so clearing it makes the new rights visible
// to the web app.
async fn clear_effective_permissions(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let holders = Query::select()
        .column(UserRoleAssignments::UserId)
        .from(UserRoleAssignments::Table)
        .and_where(
            Expr::col(UserRoleAssignments::RoleId)
                .in_subquery(built_in(ADDED.iter().chain(REMOVED).map(|(role, _)| role))),
        )
        .to_owned();
    manager
        .exec_stmt(
            Query::update()
                .table(Users::Table)
                .value(Users::EffectivePermissions, Expr::cust("NULL"))
                .and_where(Expr::col(Users::Id).in_subquery(holders))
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
    #[sea_orm(iden = "isSystem")]
    IsSystem,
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
enum UserRoleAssignments {
    #[sea_orm(iden = "user_role_assignments")]
    Table,
    #[sea_orm(iden = "userId")]
    UserId,
    #[sea_orm(iden = "roleId")]
    RoleId,
}

#[derive(DeriveIden)]
enum Users {
    #[sea_orm(iden = "users")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
    #[sea_orm(iden = "effectivePermissions")]
    EffectivePermissions,
}
