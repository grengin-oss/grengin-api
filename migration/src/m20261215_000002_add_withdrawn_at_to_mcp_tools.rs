// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

// Set when a sync switches a tool off because its server stopped offering it, so that a returning
// tool comes back on while one an admin switched off stays off. Tools that are already off keep
// NULL: nothing recorded why, so they wait for an admin.
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(McpTools::Table)
                    .add_column_if_not_exists(
                        ColumnDef::new(McpTools::WithdrawnAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(McpTools::Table)
                    .drop_column(McpTools::WithdrawnAt)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum McpTools {
    #[sea_orm(iden = "mcp_tools")]
    Table,
    #[sea_orm(iden = "withdrawnAt")]
    WithdrawnAt,
}
