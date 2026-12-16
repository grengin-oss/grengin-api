// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, FromQueryResult,
    sea_query::{Alias, Expr, Func, Query, SelectStatement},
};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::{
        analytics::ModelUsage,
        me::{OwnUsage, OwnUsageDay, OwnUsageQuery},
    },
    models::usage_logs,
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
// A reply charged in several steps has one row per step, each with its tokens so far, so its
// tokens are the largest of them and its cost is the sum.
fn charged_usage(user_id: Uuid, from: DateTime<Utc>, until: DateTime<Utc>) -> SelectStatement {
    let request = Alias::new("request");
    let column = |name: &str| (request.clone(), Alias::new(name));
    let per_request = Query::select()
        .expr_as(
            Expr::cust(r#"(MIN("timestamp") AT TIME ZONE 'UTC')::date"#),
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
            Expr::col(usage_logs::Column::TotalTokens).max(),
            Alias::new("tokens"),
        )
        .expr_as(
            Expr::col(usage_logs::Column::CostUsd).sum(),
            Alias::new("cost"),
        )
        .from(usage_logs::Entity)
        .and_where(Expr::col(usage_logs::Column::UserId).eq(user_id))
        .and_where(Expr::col(usage_logs::Column::Timestamp).gte(from))
        .and_where(Expr::col(usage_logs::Column::Timestamp).lt(until))
        .group_by_columns([
            usage_logs::Column::Identifier,
            usage_logs::Column::ModelProvider,
            usage_logs::Column::ModelName,
        ])
        .to_owned();
    Query::select()
        .column(column("day"))
        .column(column("model_provider"))
        .column(column("model_name"))
        .expr_as(
            Func::count(Expr::col(column("day"))),
            Alias::new("requests"),
        )
        .expr_as(
            Expr::col(column("tokens")).sum().cast_as("bigint"),
            Alias::new("tokens"),
        )
        .expr_as(Expr::col(column("cost")).sum(), Alias::new("cost"))
        .from_subquery(per_request, request.clone())
        .group_by_columns([
            column("day"),
            column("model_provider"),
            column("model_name"),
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
        for (user, item, model, tokens, cost, at) in [
            (me, "reply", "big", 60, "0.2", "2026-12-01T00:00:00Z"),
            (me, "reply", "big", 100, "0.3", "2026-12-01T00:00:01Z"),
            (me, "title", "small", 40, "0.1", "2026-12-02T23:59:59.9Z"),
            (me, "early", "big", 900, "9", "2026-11-30T23:59:59Z"),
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
        let claims = Claims {
            sub: "me".into(),
            name: None,
            user_id: me,
            exp: usize::MAX,
        };
        let Json(usage) = get_my_usage(
            claims,
            State(state),
            Query(query(Some("2026-12-01"), Some("2026-12-02"))),
        )
        .await
        .expect("usage");
        assert_eq!(
            (usage.total_requests, usage.total_tokens, usage.total_cost),
            (2, 140, 0.6)
        );
        let models: Vec<_> = usage
            .by_model
            .iter()
            .map(|row| {
                (
                    row.model_name.as_str(),
                    row.total_requests,
                    row.total_tokens,
                )
            })
            .collect();
        assert_eq!(models, [("big", 1, 100), ("small", 1, 40)]);
        assert_eq!(
            usage.by_day,
            [("2026-12-01", 100, 0.5), ("2026-12-02", 40, 0.1)].map(|(day, tokens, cost)| {
                OwnUsageDay {
                    date: date(day),
                    total_requests: 1,
                    total_tokens: tokens,
                    total_cost: cost,
                }
            })
        );
        fresh.remove().await;
    }
}
