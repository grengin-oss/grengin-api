// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, TransactionTrait,
};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::me::{BudgetRaiseRequestResponse, BudgetStatusLevel, MyBudgetStatus},
    models::{
        departments::{self, BudgetPeriod},
        notifications, users,
    },
    services::{
        budget_allocation::{
            BudgetHealth, DepartmentBudgetStatus, period_bounds, read_department_budget_status,
            used_ratio,
        },
        chat_stream_helpers::{DepartmentBudgetGate, budget_status_gate},
        department_access::budget_allocator_ids,
        notifications::{NotificationDraft, announce, insert_notifications},
    },
    state::SharedState,
};

const BUDGET_RAISE_REQUESTED_KIND: &str = "budget.raise_requested";

struct RaisableBudget {
    name: String,
    parent_id: Option<Uuid>,
    allocated: Decimal,
    period: BudgetPeriod,
}

fn db_error(error: DbErr) -> AuthError {
    eprintln!("own budget error: {error}");
    AuthError::DbTimeout
}

fn status_level(health: BudgetHealth) -> BudgetStatusLevel {
    match health {
        BudgetHealth::Exhausted => BudgetStatusLevel::Exhausted,
        BudgetHealth::Low => BudgetStatusLevel::Low,
        BudgetHealth::Healthy | BudgetHealth::Unlimited => BudgetStatusLevel::OnTrack,
    }
}

struct LimitingBudget {
    status: DepartmentBudgetStatus,
    limit: Decimal,
}

// The budget the user's chats are charged to or, while a used-up budget further up pauses them,
// that one: it is what has to be raised or reset. None when nothing limits the user.
async fn limiting_budget(
    db: &DatabaseConnection,
    user_id: Uuid,
) -> Result<Option<LimitingBudget>, AuthError> {
    let department_id = users::Entity::find_by_id(user_id)
        .select_only()
        .column(users::Column::DepartmentId)
        .into_tuple::<Option<Uuid>>()
        .one(db)
        .await
        .map_err(db_error)?
        .flatten();
    let Some(department_id) = department_id else {
        return Ok(None);
    };
    let mut status = read_department_budget_status(db, department_id)
        .await
        .map_err(db_error)?;
    if status.allocated <= Decimal::ZERO {
        return Ok(None);
    }
    // Shares handed to other teams are neither this team's to spend nor spent by it.
    let mut limit = (status.allocated - status.distributed).max(Decimal::ZERO);
    while let Some(above) = status.blocked_by {
        status = read_department_budget_status(db, above)
            .await
            .map_err(db_error)?;
        limit = status.allocated;
    }
    Ok(Some(LimitingBudget { status, limit }))
}

pub async fn load(db: &DatabaseConnection, user_id: Uuid) -> Result<MyBudgetStatus, AuthError> {
    let Some(LimitingBudget {
        status: budget,
        limit,
    }) = limiting_budget(db, user_id).await?
    else {
        return Ok(MyBudgetStatus::default());
    };
    let name = departments::Entity::find_by_id(budget.owner)
        .select_only()
        .column(departments::Column::Name)
        .into_tuple::<String>()
        .one(db)
        .await
        .map_err(db_error)?
        .ok_or(AuthError::ResourceNotFound)?;
    let spent = (limit - budget.available).max(Decimal::ZERO);
    let health = BudgetHealth::classify(budget.allocated, budget.distributed, budget.available);
    let (period_start, period_end) = period_bounds(&budget.period, Utc::now());
    let blocked = budget_status_gate(&budget) == DepartmentBudgetGate::Block;
    Ok(MyBudgetStatus {
        configured: true,
        department_id: Some(budget.owner),
        department_name: Some(name),
        period: Some(budget.period),
        period_start: Some(period_start),
        period_end: Some(period_end),
        limit: limit.to_f64(),
        spent: spent.to_f64(),
        remaining: budget.available.to_f64(),
        used_ratio: Some(used_ratio(spent, limit).unwrap_or(1.0)),
        status: Some(status_level(health)),
        action_on_exceed: Some(budget.action_on_exceed),
        blocked,
    })
}

// Whoever asks first for a given amount tells the people who can change it, once.
pub async fn request_raise(
    state: &SharedState,
    user_id: Uuid,
) -> Result<BudgetRaiseRequestResponse, AuthError> {
    let department_id = limiting_budget(&state.database, user_id)
        .await?
        .ok_or(AuthError::InvalidRequest { field: "budget" })?
        .status
        .owner;

    let txn = state.database.begin().await.map_err(db_error)?;
    let budget = lock_budget(&txn, department_id).await?;
    let (period_start, _) = period_bounds(&budget.period, Utc::now());
    if last_requested_allocation(&txn, department_id, period_start).await? == Some(budget.allocated)
    {
        return Ok(BudgetRaiseRequestResponse {
            department_id,
            notified: 0,
            already_requested: true,
        });
    }
    let recipients = budget_allocator_ids(&txn, budget.parent_id).await?;
    let draft = NotificationDraft {
        department_id: Some(department_id),
        kind: BUDGET_RAISE_REQUESTED_KIND.to_string(),
        title: format!("Budget raise requested for {}", budget.name),
        body: "A member asked to raise this department's budget for the current period."
            .to_string(),
        payload: serde_json::json!({
            "department_id": department_id,
            "requested_by": user_id,
            "budget_allocated": budget.allocated.to_string(),
            "budget_period": budget.period,
            "kind": BUDGET_RAISE_REQUESTED_KIND,
        }),
        period_start,
    };
    let events = insert_notifications(&txn, recipients, &draft)
        .await
        .map_err(|error| {
            eprintln!("budget raise request error: {error:?}");
            AuthError::DbTimeout
        })?;
    txn.commit().await.map_err(db_error)?;
    Ok(BudgetRaiseRequestResponse {
        department_id,
        notified: announce(state, events),
        already_requested: false,
    })
}

// Requests for one department wait for each other here, so only the first one notifies.
async fn lock_budget<C: ConnectionTrait>(
    db: &C,
    department_id: Uuid,
) -> Result<RaisableBudget, AuthError> {
    departments::Entity::find_by_id(department_id)
        .select_only()
        .column(departments::Column::Name)
        .column(departments::Column::ParentId)
        .column(departments::Column::BudgetAllocated)
        .column(departments::Column::BudgetPeriod)
        .lock_exclusive()
        .into_tuple::<(String, Option<Uuid>, Decimal, BudgetPeriod)>()
        .one(db)
        .await
        .map_err(db_error)?
        .map(|(name, parent_id, allocated, period)| RaisableBudget {
            name,
            parent_id,
            allocated,
            period,
        })
        .ok_or(AuthError::ResourceNotFound)
}

async fn last_requested_allocation<C: ConnectionTrait>(
    db: &C,
    department_id: Uuid,
    period_start: DateTime<Utc>,
) -> Result<Option<Decimal>, AuthError> {
    let payload = notifications::Entity::find()
        .select_only()
        .column(notifications::Column::Payload)
        .filter(notifications::Column::DepartmentId.eq(department_id))
        .filter(notifications::Column::Kind.eq(BUDGET_RAISE_REQUESTED_KIND))
        .filter(notifications::Column::PeriodStart.eq(period_start))
        .order_by_desc(notifications::Column::CreatedAt)
        .into_tuple::<serde_json::Value>()
        .one(db)
        .await
        .map_err(db_error)?;
    Ok(payload.and_then(|payload| payload["budget_allocated"].as_str()?.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_meter_level_follows_the_alerts() {
        for (left, level) in [
            (21, BudgetStatusLevel::OnTrack),
            (20, BudgetStatusLevel::Low),
            (0, BudgetStatusLevel::Exhausted),
        ] {
            let health = BudgetHealth::classify(200.into(), 100.into(), left.into());
            assert_eq!(status_level(health), level, "{left} left of 100");
        }
    }
}
