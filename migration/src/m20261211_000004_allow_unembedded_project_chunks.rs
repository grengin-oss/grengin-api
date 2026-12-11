// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

// A source's text is stored even without an embedding model, so the chat can still read it.
// Raw SQL: "embedding" is a pgvector column, which sea-query cannot describe in ALTER COLUMN.
#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"ALTER TABLE "project_source_chunks"
                    ALTER COLUMN "embedding" DROP NOT NULL,
                    ALTER COLUMN "provider" DROP NOT NULL,
                    ALTER COLUMN "model" DROP NOT NULL"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            r#"UPDATE "project_sources" SET "processingStatus" = 'error',
                "processingError" = 'No embedding model is enabled on this server, so this source can''t be searched yet.'
                WHERE "id" IN (SELECT "projectSourceId" FROM "project_source_chunks"
                    WHERE "embedding" IS NULL OR "provider" IS NULL OR "model" IS NULL)"#,
        )
        .await?;
        db.execute_unprepared(
            r#"DELETE FROM "project_source_chunks"
                WHERE "embedding" IS NULL OR "provider" IS NULL OR "model" IS NULL"#,
        )
        .await?;
        db.execute_unprepared(
            r#"ALTER TABLE "project_source_chunks"
                ALTER COLUMN "embedding" SET NOT NULL,
                ALTER COLUMN "provider" SET NOT NULL,
                ALTER COLUMN "model" SET NOT NULL"#,
        )
        .await?;
        Ok(())
    }
}
