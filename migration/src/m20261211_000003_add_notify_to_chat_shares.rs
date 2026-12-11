// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

// The owner's notification choice, so an edit keeps it. Earlier shares become silent: editing
// them never pings anyone they were not already sent to.
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ChatShares::Table)
                    .add_column_if_not_exists(
                        ColumnDef::new(ChatShares::Notify)
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(ChatShares::Table)
                    .drop_column(ChatShares::Notify)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum ChatShares {
    #[sea_orm(iden = "chat_shares")]
    Table,
    #[sea_orm(iden = "notify")]
    Notify,
}
