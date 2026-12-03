// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(McpTools::Table)
                    .add_column_if_not_exists(ColumnDef::new(McpTools::Title).text().null())
                    .add_column_if_not_exists(
                        ColumnDef::new(McpTools::DestructiveHint).boolean().null(),
                    )
                    .add_column_if_not_exists(
                        ColumnDef::new(McpTools::IdempotentHint).boolean().null(),
                    )
                    .add_column_if_not_exists(
                        ColumnDef::new(McpTools::OpenWorldHint).boolean().null(),
                    )
                    .add_column_if_not_exists(
                        ColumnDef::new(McpTools::OutputSchema).json_binary().null(),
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
                    .drop_column(McpTools::Title)
                    .drop_column(McpTools::DestructiveHint)
                    .drop_column(McpTools::IdempotentHint)
                    .drop_column(McpTools::OpenWorldHint)
                    .drop_column(McpTools::OutputSchema)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum McpTools {
    #[sea_orm(iden = "mcp_tools")]
    Table,
    Title,
    #[sea_orm(iden = "destructiveHint")]
    DestructiveHint,
    #[sea_orm(iden = "idempotentHint")]
    IdempotentHint,
    #[sea_orm(iden = "openWorldHint")]
    OpenWorldHint,
    #[sea_orm(iden = "outputSchema")]
    OutputSchema,
}
