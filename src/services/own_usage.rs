// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, FromQueryResult,
    sea_query::{Alias, Expr, Query, SelectStatement},
};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::{
        analytics::ModelUsage,
        me::{OwnUsage, OwnUsageDay, OwnUsageQuery},
    },
    models::usage_logs,
    services::analytics::ensure_supported_period,
};

const DEFAULT_DAYS: i64 = 30;
const MAX_DAYS: i64 = 366;

#[derive(Debug, Clone, FromQueryResult)]
struct UsageRow {
    day: NaiveDate,
    model_provider: String,
    model_name: String,
    requests: i64,
    tokens: i64,
    cost: Decimal,
}

#[derive(Debug, Default)]
struct Totals {
    requests: i64,
    tokens: i64,
    cost: Decimal,
}

impl Totals {
    fn add(&mut self, row: &UsageRow) {
        self.requests += row.requests;
        self.tokens += row.tokens;
        self.cost += row.cost;
    }

    fn cost(&self) -> f64 {
        self.cost.to_f64().unwrap_or_default()
    }
}

fn period(query: &OwnUsageQuery, today: NaiveDate) -> Result<(NaiveDate, NaiveDate), AuthError> {
    let end = query.end_date.unwrap_or(today);
    let start = match query.start_date {
        Some(start) => start,
        None => end
            .checked_sub_signed(Duration::days(DEFAULT_DAYS - 1))
            .ok_or(AuthError::InvalidRequest { field: "end_date" })?,
    };
    ensure_supported_period(Some(start), Some(end))?;
    if (0..MAX_DAYS).contains(&(end - start).num_days()) {
        Ok((start, end))
    } else {
        Err(AuthError::InvalidRequest {
            field: "start_date",
        })
    }
}

fn summarize(start_date: NaiveDate, end_date: NaiveDate, rows: &[UsageRow]) -> OwnUsage {
    let mut total = Totals::default();
    let mut models: BTreeMap<(&str, &str), Totals> = BTreeMap::new();
    let mut days: BTreeMap<NaiveDate, Totals> = BTreeMap::new();
    for row in rows {
        total.add(row);
        models
            .entry((&row.model_provider, &row.model_name))
            .or_default()
            .add(row);
        days.entry(row.day).or_default().add(row);
    }
    let mut models: Vec<_> = models.into_iter().collect();
    models.sort_by_key(|(_, totals)| std::cmp::Reverse((totals.cost, totals.tokens)));
    OwnUsage {
        start_date,
        end_date,
        total_requests: total.requests,
        total_tokens: total.tokens,
        total_cost: total.cost(),
        by_model: models
            .into_iter()
            .map(|((provider, name), totals)| ModelUsage {
                model_provider: provider.to_string(),
                model_name: name.to_string(),
                total_requests: totals.requests,
                total_tokens: totals.tokens,
                total_cost: totals.cost(),
            })
            .collect(),
        by_day: days
            .into_iter()
            .map(|(date, totals)| OwnUsageDay {
                date,
                total_requests: totals.requests,
                total_tokens: totals.tokens,
                total_cost: totals.cost(),
            })
            .collect(),
    }
}

// usage_logs is what team budgets count. Deleting a chat deletes its messages but not its spend.
// A reply charged in several steps has one row per step, each with that step's cost and the reply's
// tokens so far. Each step counts on its own day with the tokens it added, and the first one counts
// the request. Earlier steps are read even when they precede the period, so a day's numbers don't
// depend on which period is asked for.
fn charged_usage(user_id: Uuid, from: DateTime<Utc>, until: DateTime<Utc>) -> SelectStatement {
    // sea-query renders the frame's "1 PRECEDING" as "$1PRECEDING", which Postgres rejects.
    let tokens_before = Expr::cust(
        r#"MAX("totalTokens") OVER (PARTITION BY "identifier" ORDER BY "timestamp", "totalTokens"
            ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING)"#,
    );
    let steps = Query::select()
        .columns([
            usage_logs::Column::Timestamp,
            usage_logs::Column::ModelProvider,
            usage_logs::Column::ModelName,
            usage_logs::Column::TotalTokens,
            usage_logs::Column::CostUsd,
        ])
        .expr_as(tokens_before, Alias::new("tokens_before"))
        .from(usage_logs::Entity)
        .and_where(Expr::col(usage_logs::Column::UserId).eq(user_id))
        .and_where(Expr::col(usage_logs::Column::CostUsd).gt(Decimal::ZERO))
        .and_where(Expr::col(usage_logs::Column::Timestamp).lt(until))
        .to_owned();
    Query::select()
        .expr_as(
            Expr::cust(r#"("timestamp" AT TIME ZONE 'UTC')::date"#),
            Alias::new("day"),
        )
        .expr_as(
            Expr::col(usage_logs::Column::ModelProvider),
            Alias::new("model_provider"),
        )
        .expr_as(
            Expr::col(usage_logs::Column::ModelName),
            Alias::new("model_name"),
        )
        .expr_as(
            Expr::cust(r#"COUNT(*) FILTER (WHERE "tokens_before" IS NULL)"#),
            Alias::new("requests"),
        )
        .expr_as(
            Expr::cust(r#"SUM(GREATEST("totalTokens" - COALESCE("tokens_before", 0), 0))::bigint"#),
            Alias::new("tokens"),
        )
        .expr_as(
            Expr::col(usage_logs::Column::CostUsd).sum(),
            Alias::new("cost"),
        )
        .from_subquery(steps, Alias::new("steps"))
        .and_where(Expr::col(usage_logs::Column::Timestamp).gte(from))
        .add_group_by([
            Expr::col(Alias::new("day")).into(),
            Expr::col(usage_logs::Column::ModelProvider).into(),
            Expr::col(usage_logs::Column::ModelName).into(),
        ])
        .to_owned()
}

pub async fn load(
    db: &DatabaseConnection,
    user_id: Uuid,
    query: OwnUsageQuery,
) -> Result<OwnUsage, AuthError> {
    let (start, end) = period(&query, Utc::now().date_naive())?;
    let next_day = end
        .succ_opt()
        .ok_or(AuthError::InvalidRequest { field: "end_date" })?;
    let midnight = |day: NaiveDate| day.and_time(NaiveTime::MIN).and_utc();
    let rows = UsageRow::find_by_statement(db.get_database_backend().build(&charged_usage(
        user_id,
        midnight(start),
        midnight(next_day),
    )))
    .all(db)
    .await
    .map_err(|e| {
        eprintln!("own usage lookup error: {e}");
        AuthError::DbTimeout
    })?;
    Ok(summarize(start, end, &rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::claims::Claims,
        handlers::me::get_my_usage,
        services::{
            department_helpers::tests::security_test_settings, test_database::FreshDatabase,
        },
        state::AppState,
    };
    use axum::{
        Json,
        extract::{Query, State},
    };

    fn date(value: &str) -> NaiveDate {
        value.parse().unwrap()
    }

    fn query(start: Option<&str>, end: Option<&str>) -> OwnUsageQuery {
        OwnUsageQuery {
            start_date: start.map(date),
            end_date: end.map(date),
        }
    }

    #[test]
    fn the_period_defaults_to_thirty_days_and_is_bounded() {
        let today = date("2026-12-16");
        assert_eq!(
            period(&query(None, None), today).ok(),
            Some((date("2026-11-17"), today))
        );
        assert_eq!(
            period(&query(Some("2026-12-16"), None), today).ok(),
            Some((today, today))
        );
        assert!(period(&query(Some("2025-12-16"), None), today).is_ok());
        assert!(period(&query(Some("2025-12-15"), None), today).is_err());
        assert!(period(&query(Some("2026-12-17"), None), today).is_err());
        let earliest = OwnUsageQuery {
            start_date: None,
            end_date: Some(NaiveDate::MIN),
        };
        assert!(period(&earliest, today).is_err());
        let ancient = NaiveDate::from_ymd_opt(-5000, 1, 1);
        let before_postgres = OwnUsageQuery {
            start_date: ancient,
            end_date: ancient,
        };
        assert!(matches!(
            period(&before_postgres, today),
            Err(AuthError::InvalidRequest { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn people_see_their_own_usage_and_nobody_elses() {
        let fresh = FreshDatabase::create().await;
        let [me, other] = std::array::from_fn(|_| Uuid::new_v4());
        let mut sql = String::new();
        for (user, name) in [(me, "me"), (other, "other")] {
            sql.push_str(&format!(
                r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES ('{user}', 'active', '{name}@example.invalid', true, false, now(), now(), now());
                   INSERT INTO conversations (id, "userId", "modelProvider", "modelName", "createdAt", "updatedAt", "messageCount", "totalTokens", "totalCost")
                     VALUES ('{user}', '{user}', 'openai', 'big', now(), now(), 1, 0, 0);"#
            ));
        }
        // "reply" is charged before and after midnight, "early" from before the period into it.
        for (user, item, model, tokens, cost, at) in [
            (me, "early", "big", 900, "9", "2026-11-30T23:59:59Z"),
            (me, "early", "big", 950, "0.4", "2026-12-01T00:00:00Z"),
            (me, "reply", "big", 60, "0.2", "2026-12-01T23:59:59Z"),
            (me, "reply", "big", 100, "0.3", "2026-12-02T00:00:01Z"),
            (me, "title", "small", 40, "0.1", "2026-12-02T23:59:59.9Z"),
            (me, "free", "embedding", 700, "0", "2026-12-02T10:00:00Z"),
            (me, "late", "big", 900, "9", "2026-12-03T00:00:00Z"),
            (other, "theirs", "big", 900, "9", "2026-12-01T10:00:00Z"),
        ] {
            sql.push_str(&format!(
                r#"INSERT INTO usage_logs (id, identifier, "userId", "modelProvider", "modelName", "conversationId", "requestTokens", "responseTokens", "totalTokens", "costUsd", "latencyMs", "timestamp", status)
                     VALUES (gen_random_uuid(), '{item}', '{user}', 'openai', '{model}', '{user}', 0, 0, {tokens}, {cost}, 0, '{at}', 'charged');"#
            ));
        }
        // The chat and its messages are gone; what it cost is not.
        sql.push_str(&format!("DELETE FROM conversations WHERE id = '{me}';"));
        fresh.db.execute_unprepared(&sql).await.expect("fixture");
        let state = AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        let claims = || Claims {
            sub: "me".into(),
            name: None,
            user_id: me,
            exp: usize::MAX,
        };
        let usage = async |start: &str, end: &str| {
            let Json(usage) = get_my_usage(
                claims(),
                State(state.clone()),
                Query(query(Some(start), Some(end))),
            )
            .await
            .expect("usage");
            usage
        };
        let day = |day: &str, requests, tokens, cost| OwnUsageDay {
            date: date(day),
            total_requests: requests,
            total_tokens: tokens,
            total_cost: cost,
        };
        let first = day("2026-12-01", 1, 110, 0.6);
        let second = day("2026-12-02", 1, 80, 0.4);
        let both = usage("2026-12-01", "2026-12-02").await;
        assert_eq!(
            (both.total_requests, both.total_tokens, both.total_cost),
            (2, 190, 1.0)
        );
        let models: Vec<_> = both
            .by_model
            .iter()
            .map(|row| {
                (
                    row.model_name.as_str(),
                    row.total_requests,
                    row.total_tokens,
                    row.total_cost,
                )
            })
            .collect();
        assert_eq!(models, [("big", 1, 150, 0.9), ("small", 1, 40, 0.1)]);
        assert_eq!(both.by_day, [first, second]);
        for shown in &both.by_day {
            let alone = usage(&shown.date.to_string(), &shown.date.to_string()).await;
            assert_eq!(alone.by_day.as_slice(), std::slice::from_ref(shown));
        }
        fresh.remove().await;
    }
}
