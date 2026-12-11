// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

// Google Basic Apps and Microsoft 365 become available to everyone. Only installs still on the
// admin-only default with no per-server or per-tool rules change, so a deliberate setup stays.
// JSONB path filters have no sea-query builder form, hence raw SQL.
fn switch(from: &str, to: &str) -> String {
    format!(
        r#"UPDATE mcp_servers s
           SET "defaultAccess" = '{to}', "updatedAt" = now()
           WHERE s."defaultAccess" = '{from}'
             AND s."connectionConfig" -> 'connector_plugin' -> 'manifest' ->> 'id'
                 IN ('google-basic', 'microsoft-365')
             AND NOT EXISTS (
               SELECT 1 FROM mcp_access_policies p
               WHERE p."serverId" = s.id
                  OR p."toolId" IN (SELECT t.id FROM mcp_tools t WHERE t."serverId" = s.id)
             );"#
    )
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(&switch("admin_only", "all_users"))
            .await
            .map(drop)
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(&switch("all_users", "admin_only"))
            .await
            .map(drop)
    }
}
