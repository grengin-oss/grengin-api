// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{env, time::Duration};

use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, DbErr, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, TransactionTrait,
};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    auth::{error::AuthError, permissions::ROLE_SUPER_ADMIN},
    dto::audit_logs::{AuditLogEntry, AuditLogsRedactedPayload},
    models::audit_logs,
    services::{
        audit_redaction::redact_stored_details, auth_audit::record_required_auth_event,
        authorization::AuthorizationService,
    },
};

const DEFAULT_RETENTION_DAYS: i64 = 365;
const DEFAULT_PAGE: u64 = 1;
const DEFAULT_LIMIT: u64 = 50;
const MAX_LIMIT: u64 = 500;

#[derive(Debug, Clone)]
pub struct AuditLogCreate {
    pub user_id: Option<Uuid>,
    pub action: String,
    pub resource_type: Option<String>,
    pub resource_id: Option<String>,
    pub details: Option<Value>,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AuditLogFilters {
    pub user_id: Option<Uuid>,
    pub action: Option<String>,
    pub start_date: Option<DateTime<Utc>>,
    pub end_date: Option<DateTime<Utc>>,
    pub page: u64,
    pub limit: u64,
}

#[derive(Debug, Clone)]
pub struct AuditLogPage {
    pub items: Vec<audit_logs::Model>,
    pub total: u64,
    pub page: u64,
    pub limit: u64,
}

pub async fn record_audit_log(db: &DatabaseConnection, input: AuditLogCreate) -> Result<(), DbErr> {
    let row = audit_logs::ActiveModel {
        id: Set(Uuid::new_v4()),
        user_id: Set(input.user_id),
        action: Set(input.action),
        resource_type: Set(input.resource_type),
        resource_id: Set(input.resource_id),
        details: Set(input.details),
        ip_address: Set(input.ip_address),
        user_agent: Set(input.user_agent),
        created_at: Set(Utc::now()),
    };
    row.insert(db).await?;
    Ok(())
}

pub async fn list_audit_logs(
    db: &DatabaseConnection,
    filters: AuditLogFilters,
) -> Result<AuditLogPage, DbErr> {
    let page = if filters.page == 0 {
        DEFAULT_PAGE
    } else {
        filters.page
    };
    let limit = normalize_limit(filters.limit);

    let mut query = audit_logs::Entity::find();
    if let Some(user_id) = filters.user_id {
        query = query.filter(audit_logs::Column::UserId.eq(user_id));
    }
    if let Some(action) = filters.action.as_ref() {
        query = query.filter(audit_logs::Column::Action.eq(action));
    }
    if let Some(start_date) = filters.start_date {
        query = query.filter(audit_logs::Column::CreatedAt.gte(start_date));
    }
    if let Some(end_date) = filters.end_date {
        query = query.filter(audit_logs::Column::CreatedAt.lte(end_date));
    }

    let total = query.clone().count(db).await?;
    let paginator = query
        .order_by_desc(audit_logs::Column::CreatedAt)
        .paginate(db, limit);
    let items = paginator.fetch_page(page.saturating_sub(1)).await?;

    Ok(AuditLogPage {
        items,
        total,
        page,
        limit,
    })
}

pub fn redaction_target_allowed(actor_id: Uuid, user_id: Uuid) -> bool {
    actor_id != user_id
}

// Redaction is destructive, so it needs Super Admin rather than the read-only audit permission, can
// never erase the caller's own trail, and is itself recorded in the separate auth audit table.
pub async fn redact_user_logs(
    db: &DatabaseConnection,
    actor_id: Uuid,
    user_id: Uuid,
) -> Result<u64, AuthError> {
    if !redaction_target_allowed(actor_id, user_id)
        || !AuthorizationService::new(db)
            .user_has_role_name(actor_id, ROLE_SUPER_ADMIN)
            .await?
    {
        return Err(AuthError::PermissionDenied);
    }
    let txn = db.begin().await.map_err(redaction_error)?;
    let rows = audit_logs::Entity::find()
        .filter(audit_logs::Column::UserId.eq(user_id))
        .all(&txn)
        .await
        .map_err(redaction_error)?;
    let mut updated = 0u64;
    for row in rows {
        let mut active: audit_logs::ActiveModel = row.into();
        active.ip_address = Set(None);
        active.user_agent = Set(None);
        active.details = Set(Some(serde_json::json!({
            "gdpr_redacted": true
        })));
        active.update(&txn).await.map_err(redaction_error)?;
        updated += 1;
    }
    record_required_auth_event(
        &txn,
        "audit.user_logs_redacted",
        Some(actor_id),
        AuditLogsRedactedPayload {
            target_user_id: user_id,
            redacted_count: updated,
        },
    )
    .await?;
    txn.commit().await.map_err(redaction_error)?;
    Ok(updated)
}

fn redaction_error(error: DbErr) -> AuthError {
    eprintln!("audit logs redact error: {error}");
    AuthError::DbTimeout
}

pub async fn prune_expired_logs(
    db: &DatabaseConnection,
    retention_days: i64,
) -> Result<u64, DbErr> {
    if retention_days <= 0 {
        return Ok(0);
    }
    let cutoff = Utc::now() - ChronoDuration::days(retention_days);
    let result = audit_logs::Entity::delete_many()
        .filter(audit_logs::Column::CreatedAt.lt(cutoff))
        .exec(db)
        .await?;
    Ok(result.rows_affected)
}

pub fn spawn_audit_log_retention_worker(db: DatabaseConnection) {
    let retention_days = audit_log_retention_days();
    if retention_days <= 0 {
        return;
    }
    let sweep_hours = env::var("AUDIT_LOG_RETENTION_SWEEP_HOURS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(24);
    tokio::spawn(async move {
        if let Err(err) = prune_expired_logs(&db, retention_days).await {
            eprintln!("audit log retention cleanup error: {err}");
        }
        let interval = Duration::from_secs(sweep_hours * 3600);
        loop {
            tokio::time::sleep(interval).await;
            if let Err(err) = prune_expired_logs(&db, retention_days).await {
                eprintln!("audit log retention cleanup error: {err}");
            }
        }
    });
}

pub fn parse_start_date(raw: Option<&str>) -> Option<DateTime<Utc>> {
    raw.and_then(|value| parse_datetime_or_date(value, true))
}

pub fn parse_end_date(raw: Option<&str>) -> Option<DateTime<Utc>> {
    raw.and_then(|value| parse_datetime_or_date(value, false))
}

fn parse_datetime_or_date(value: &str, start_of_day: bool) -> Option<DateTime<Utc>> {
    if let Ok(datetime) = DateTime::parse_from_rfc3339(value) {
        return Some(datetime.with_timezone(&Utc));
    }
    let parsed_date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    let naive = if start_of_day {
        parsed_date.and_hms_opt(0, 0, 0)?
    } else {
        parsed_date.and_hms_opt(23, 59, 59)?
    };
    Some(DateTime::from_naive_utc_and_offset(naive, Utc))
}

pub fn normalize_limit(limit: u64) -> u64 {
    if limit == 0 {
        return DEFAULT_LIMIT;
    }
    limit.min(MAX_LIMIT)
}

fn audit_log_retention_days() -> i64 {
    env::var("AUDIT_LOG_RETENTION_DAYS")
        .ok()
        .and_then(|raw| raw.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_RETENTION_DAYS)
}

pub const EXPORT_BATCH_LIMIT: u64 = 500;

pub fn to_entry(model: audit_logs::Model) -> AuditLogEntry {
    let details = model
        .details
        .map(|details| redact_stored_details(details, model.resource_type.as_deref()));
    AuditLogEntry {
        id: model.id,
        user_id: model.user_id,
        action: model.action,
        resource_type: model.resource_type,
        resource_id: model.resource_id,
        details,
        ip_address: model.ip_address,
        user_agent: model.user_agent,
        created_at: model.created_at,
    }
}

pub fn export_max_rows() -> u64 {
    env::var("AUDIT_LOG_EXPORT_MAX_ROWS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(50_000)
}

// Spreadsheets run a cell that starts with one of these as a formula, and the User-Agent is whatever
// the client sent. An apostrophe in front makes it text. Where the list separator is a semicolon,
// Excel also starts a cell at each one inside a value.
fn defuse_formulas(value: &str) -> String {
    let mut safe = String::with_capacity(value.len());
    let mut starts_cell = true;
    for character in value.chars() {
        if starts_cell && matches!(character, '=' | '+' | '-' | '@' | '＝' | '＋' | '－' | '＠')
        {
            safe.push('\'');
        }
        starts_cell = character == ';'
            || character.is_control()
            || (starts_cell && (character.is_whitespace() || character == '"'));
        safe.push(character);
    }
    safe
}

fn csv_field(value: &str) -> String {
    let value = defuse_formulas(value);
    if value.contains(',') || value.contains('"') || value.contains('\n') || value.contains('\r') {
        return format!("\"{}\"", value.replace('"', "\"\""));
    }
    value
}

pub fn render_csv(entries: &[AuditLogEntry]) -> String {
    let mut lines = Vec::with_capacity(entries.len() + 1);
    lines.push(
        "id,user_id,action,resource_type,resource_id,ip_address,user_agent,created_at,details"
            .to_string(),
    );
    for entry in entries {
        let details = entry
            .details
            .as_ref()
            .map(|value| value.to_string())
            .unwrap_or_default();
        let row = [
            csv_field(&entry.id.to_string()),
            csv_field(&entry.user_id.map(|v| v.to_string()).unwrap_or_default()),
            csv_field(&entry.action),
            csv_field(&entry.resource_type.clone().unwrap_or_default()),
            csv_field(&entry.resource_id.clone().unwrap_or_default()),
            csv_field(&entry.ip_address.clone().unwrap_or_default()),
            csv_field(&entry.user_agent.clone().unwrap_or_default()),
            csv_field(&entry.created_at.to_rfc3339()),
            csv_field(&details),
        ]
        .join(",");
        lines.push(row);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::csv::CsvReader;

    #[test]
    fn formulas_in_exported_fields_are_text() {
        for (value, exported) in [
            ("=1+1", "'=1+1"),
            ("+1", "'+1"),
            ("-1", "'-1"),
            ("@SUM(A1)", "'@SUM(A1)"),
            ("＝1", "'＝1"),
            (" \t=1", " \t'=1"),
            ("\"=1\"", "\"'=1\""),
            ("x;=cmd|' /C calc'!A0", "x;'=cmd|' /C calc'!A0"),
            ("x\r\n=1", "x\r\n'=1"),
            ("Bot/2.1 (a; +http://b)", "Bot/2.1 (a; '+http://b)"),
        ] {
            assert_eq!(defuse_formulas(value), exported);
        }
        for value in [
            "Mozilla/5.0 (X11; Linux x86_64)",
            "admin_user-updated",
            r#"{"a":"b=c"}"#,
            "2026-12-16T10:00:00+00:00",
        ] {
            assert_eq!(defuse_formulas(value), value);
        }
    }

    #[test]
    fn an_exported_row_reads_back_with_its_formulas_defused() {
        let csv = render_csv(&[AuditLogEntry {
            id: Uuid::nil(),
            user_id: None,
            action: "login".into(),
            resource_type: None,
            resource_id: Some("-2".into()),
            details: Some(serde_json::json!({ "name": "a, \"b\"" })),
            ip_address: None,
            user_agent: Some("=HYPERLINK(\"https://a.example\",\"b\")".into()),
            created_at: DateTime::UNIX_EPOCH,
        }]);
        let rows = CsvReader::new(csv.as_bytes()).records();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][4], "'-2");
        assert_eq!(rows[0][6], "'=HYPERLINK(\"https://a.example\",\"b\")");
        assert_eq!(rows[0][8], r#"{"name":"a, \"b\""}"#);
    }
}
