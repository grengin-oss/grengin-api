// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

// Budgets summed spend by each person's current department, so moving someone took their past
// spend with them and reopened a budget they had used up. Spend now stays with the department it
// was made in. A trigger fills it in because message spend is itself recorded by a trigger; SeaORM
// cannot define triggers. Earlier rows get the person's department at this moment, the one they
// were already counted under. The lock keeps a row from landing between the backfill and the trigger.
const UP: &str = r#"
LOCK TABLE usage_logs IN SHARE ROW EXCLUSIVE MODE;

UPDATE usage_logs l SET department = u."departmentId"::text
FROM users u WHERE u.id = l."userId" AND l.department IS DISTINCT FROM u."departmentId"::text;

CREATE INDEX idx_usage_logs_department_timestamp ON usage_logs (department, "timestamp");

CREATE FUNCTION set_usage_department() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.department IS NULL THEN
        SELECT "departmentId"::text INTO NEW.department FROM users WHERE id = NEW."userId";
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER set_usage_department BEFORE INSERT ON usage_logs
    FOR EACH ROW EXECUTE FUNCTION set_usage_department();
"#;

const DOWN: &str = r#"
DROP TRIGGER IF EXISTS set_usage_department ON usage_logs;
DROP FUNCTION IF EXISTS set_usage_department();
DROP INDEX IF EXISTS idx_usage_logs_department_timestamp;
"#;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(UP)
            .await
            .map(|_| ())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN)
            .await
            .map(|_| ())
    }
}
