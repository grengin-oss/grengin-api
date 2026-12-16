// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use chrono::{Duration, NaiveDate, NaiveTime, Utc};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, FromQueryResult, JoinType, QueryFilter,
    QuerySelect, RelationTrait,
    sea_query::{Expr, Func, SimpleExpr},
};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::{
        analytics::ModelUsage,
        me::{OwnUsage, OwnUsageDay, OwnUsageQuery},
    },
    models::{
        conversations,
        messages::{self, ChatRole},
    },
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
    let day: SimpleExpr = Expr::cust(r#"("messages"."createdAt" AT TIME ZONE 'UTC')::date"#);
    let sent = Expr::case(
        Expr::col((messages::Entity, messages::Column::Role)).eq(ChatRole::User),
        1,
    )
    .finally(0);
    let rows = messages::Entity::find()
        .select_only()
        .expr_as(day.clone(), "day")
        .column_as(messages::Column::ModelProvider, "model_provider")
        .column_as(messages::Column::ModelName, "model_name")
        .expr_as(Func::sum(sent), "requests")
        .expr_as(
            Expr::col((messages::Entity, messages::Column::TotalTokens))
                .sum()
                .cast_as("bigint"),
            "tokens",
        )
        .expr_as(
            Expr::col((messages::Entity, messages::Column::Cost)).sum(),
            "cost",
        )
        .join(JoinType::InnerJoin, messages::Relation::Conversations.def())
        .filter(conversations::Column::UserId.eq(user_id))
        .filter(messages::Column::Deleted.eq(false))
        .filter(messages::Column::CreatedAt.gte(midnight(start)))
        .filter(messages::Column::CreatedAt.lt(midnight(next_day)))
        .group_by(day)
        .group_by(messages::Column::ModelProvider)
        .group_by(messages::Column::ModelName)
        .into_model::<UsageRow>()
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
    use axum::{
        Json,
        extract::{Query, State},
    };
    use sea_orm::ConnectionTrait;

    use crate::{
        auth::claims::Claims,
        handlers::me::get_my_usage,
        services::{
            department_helpers::tests::security_test_settings, test_database::FreshDatabase,
        },
        state::AppState,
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
        for (user, role, model, tokens, cost, at, deleted) in [
            (me, "user", "big", 0, "0", "2026-12-01T00:00:00Z", false),
            (
                me,
                "assistant",
                "big",
                100,
                "0.5",
                "2026-12-01T00:00:01Z",
                false,
            ),
            (me, "user", "free", 0, "0", "2026-12-02T23:59:58Z", false),
            (
                me,
                "assistant",
                "free",
                40,
                "0",
                "2026-12-02T23:59:59.9Z",
                false,
            ),
            (
                me,
                "assistant",
                "big",
                900,
                "9",
                "2026-12-02T10:00:00Z",
                true,
            ),
            (
                me,
                "assistant",
                "big",
                900,
                "9",
                "2026-11-30T23:59:59Z",
                false,
            ),
            (
                me,
                "assistant",
                "big",
                900,
                "9",
                "2026-12-03T00:00:00Z",
                false,
            ),
            (
                other,
                "assistant",
                "big",
                900,
                "9",
                "2026-12-01T10:00:00Z",
                false,
            ),
        ] {
            sql.push_str(&format!(
                r#"INSERT INTO messages (id, "conversationId", role, "messageContent", "modelProvider", "modelName", "requestTokens", "responseTokens", "toolsCalls", "toolsResults", "createdAt", "updatedAt", "totalTokens", latency, cost, deleted)
                     VALUES (gen_random_uuid(), '{user}', '{role}', 'text', 'openai', '{model}', 0, 0, '{{}}', '{{}}', '{at}', '{at}', {tokens}, 0, {cost}, {deleted});"#
            ));
        }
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
            (2, 140, 0.5)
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
        assert_eq!(models, [("big", 1, 100), ("free", 1, 40)]);
        assert_eq!(
            usage.by_day,
            [("2026-12-01", 100, 0.5), ("2026-12-02", 40, 0.0)].map(|(day, tokens, cost)| {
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
