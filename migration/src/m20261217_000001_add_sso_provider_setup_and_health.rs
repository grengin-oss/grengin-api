// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

// Sign-in outcomes get their own table: sign-ins would otherwise write to the provider rows,
// which admin changes lock and whose updatedAt is the runtime's revision.
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(SsoProviders::Table)
                    .add_column(
                        ColumnDef::new(SsoProviders::ClientSecretExpiresAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(SsoProviderHealth::Table)
                    .col(
                        ColumnDef::new(SsoProviderHealth::ProviderId)
                            .uuid()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(SsoProviderHealth::LastSuccessAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(SsoProviderHealth::LastFailureAt)
                            .timestamp_with_time_zone()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(SsoProviderHealth::LastFailureReason)
                            .text()
                            .null(),
                    )
                    .col(
                        ColumnDef::new(SsoProviderHealth::UpdatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_sso_provider_health_provider")
                            .from(SsoProviderHealth::Table, SsoProviderHealth::ProviderId)
                            .to(SsoProviders::Table, SsoProviders::Id)
                            .on_delete(ForeignKeyAction::Cascade)
                            .on_update(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(SsoProviderHealth::Table).to_owned())
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(SsoProviders::Table)
                    .drop_column(SsoProviders::ClientSecretExpiresAt)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum SsoProviders {
    Table,
    Id,
    #[sea_orm(iden = "clientSecretExpiresAt")]
    ClientSecretExpiresAt,
}

#[derive(DeriveIden)]
enum SsoProviderHealth {
    Table,
    #[sea_orm(iden = "providerId")]
    ProviderId,
    #[sea_orm(iden = "lastSuccessAt")]
    LastSuccessAt,
    #[sea_orm(iden = "lastFailureAt")]
    LastFailureAt,
    #[sea_orm(iden = "lastFailureReason")]
    LastFailureReason,
    #[sea_orm(iden = "updatedAt")]
    UpdatedAt,
}
