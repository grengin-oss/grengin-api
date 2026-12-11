// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::{prelude::*, sea_orm::ConnectionTrait};

#[derive(DeriveMigrationName)]
pub struct Migration;

// Migrations run before the bootstrap owner exists, so an empty users table here is a new
// workspace. The API installs each listed connector once and then deletes its row.
const STARTER_CONNECTORS: [&str; 2] = ["google-basic", "microsoft-365"];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(PendingStarterConnectors::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(PendingStarterConnectors::PluginId)
                            .string()
                            .not_null()
                            .primary_key(),
                    )
                    .col(
                        ColumnDef::new(PendingStarterConnectors::CreatedAt)
                            .timestamp_with_time_zone()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .to_owned(),
            )
            .await?;
        let users = manager
            .get_connection()
            .query_one(sea_orm::Statement::from_string(
                manager.get_database_backend(),
                "SELECT COUNT(*) AS n FROM users",
            ))
            .await?
            .map(|row| row.try_get::<i64>("", "n"))
            .transpose()?
            .unwrap_or(0);
        if users > 0 {
            return Ok(());
        }
        let mut insert = Query::insert();
        insert
            .into_table(PendingStarterConnectors::Table)
            .columns([PendingStarterConnectors::PluginId])
            .on_conflict(
                OnConflict::column(PendingStarterConnectors::PluginId)
                    .do_nothing()
                    .to_owned(),
            );
        for plugin_id in STARTER_CONNECTORS {
            insert.values_panic([plugin_id.into()]);
        }
        manager.exec_stmt(insert.to_owned()).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(PendingStarterConnectors::Table)
                    .if_exists()
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum PendingStarterConnectors {
    #[sea_orm(iden = "pending_starter_connectors")]
    Table,
    #[sea_orm(iden = "pluginId")]
    PluginId,
    #[sea_orm(iden = "createdAt")]
    CreatedAt,
}
