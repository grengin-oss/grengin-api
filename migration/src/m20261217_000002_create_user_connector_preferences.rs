// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(UserConnectorPreferences::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(UserConnectorPreferences::UserId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(UserConnectorPreferences::ServerId)
                            .uuid()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(UserConnectorPreferences::EnabledInChat)
                            .boolean()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(UserConnectorPreferences::UpdatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .primary_key(
                        Index::create()
                            .col(UserConnectorPreferences::UserId)
                            .col(UserConnectorPreferences::ServerId),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk-user-connector-preferences-user-id")
                            .from(
                                UserConnectorPreferences::Table,
                                UserConnectorPreferences::UserId,
                            )
                            .to(Users::Table, Users::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk-user-connector-preferences-server-id")
                            .from(
                                UserConnectorPreferences::Table,
                                UserConnectorPreferences::ServerId,
                            )
                            .to(McpServers::Table, McpServers::Id)
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(UserConnectorPreferences::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum UserConnectorPreferences {
    #[sea_orm(iden = "user_connector_preferences")]
    Table,
    #[sea_orm(iden = "userId")]
    UserId,
    #[sea_orm(iden = "serverId")]
    ServerId,
    #[sea_orm(iden = "enabledInChat")]
    EnabledInChat,
    #[sea_orm(iden = "updatedAt")]
    UpdatedAt,
}

#[derive(DeriveIden)]
enum Users {
    #[sea_orm(iden = "users")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
}

#[derive(DeriveIden)]
enum McpServers {
    #[sea_orm(iden = "mcp_servers")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
}
