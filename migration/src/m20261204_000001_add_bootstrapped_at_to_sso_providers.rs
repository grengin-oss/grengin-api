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
                    .table(SsoProviders::Table)
                    .add_column_if_not_exists(
                        ColumnDef::new(SsoProviders::BootstrappedAt)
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
                    .table(SsoProviders::Table)
                    .drop_column(SsoProviders::BootstrappedAt)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum SsoProviders {
    #[sea_orm(iden = "sso_providers")]
    Table,
    #[sea_orm(iden = "bootstrappedAt")]
    BootstrappedAt,
}
