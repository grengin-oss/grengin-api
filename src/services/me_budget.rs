// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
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
        chat_stream_helpers::{DepartmentBudgetGate, budget_status_gate, department_budget_gate},
        department_access::budget_saver_ids,
        notifications::{NotificationDraft, announce, insert_notifications},
    },
    state::SharedState,
};

const BUDGET_RAISE_REQUESTED_KIND: &str = "budget.raise_requested";
const RAISE_REQUEST_ATTEMPTS: usize = 3;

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

impl LimitingBudget {
    fn resets_at(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        period_bounds(&self.status.period, now).1
    }
}

// The budget the user's chats are charged to or, while used-up budgets pause them, the one that
// resets last: chat stays paused until then. Of those that reset together it is the topmost.
// None when nothing limits the user.
async fn limiting_budget<C: ConnectionTrait>(
    db: &C,
    user_id: Uuid,
    now: DateTime<Utc>,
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
    let own = read_department_budget_status(db, department_id)
        .await
        .map_err(db_error)?;
    if own.allocated <= Decimal::ZERO {
        return Ok(None);
    }
    let mut pauses_chat =
        department_budget_gate(own.allocated, own.available, &own.action_on_exceed)
            == DepartmentBudgetGate::Block;
    let mut next = own.blocked_by;
    let mut limiting = LimitingBudget {
        // Shares handed to other teams are neither this team's to spend nor spent by it.
        limit: (own.allocated - own.distributed).max(Decimal::ZERO),
        status: own,
    };
    while let Some(above) = next {
        let status = read_department_budget_status(db, above)
            .await
            .map_err(db_error)?;
        next = status.blocked_by;
        let above = LimitingBudget {
            limit: status.allocated,
            status,
        };
        if !pauses_chat || above.resets_at(now) >= limiting.resets_at(now) {
            limiting = above;
        }
        pauses_chat = true;
    }
    Ok(Some(limiting))
}

pub async fn load(db: &DatabaseConnection, user_id: Uuid) -> Result<MyBudgetStatus, AuthError> {
    let now = Utc::now();
    let Some(LimitingBudget {
        status: budget,
        limit,
    }) = limiting_budget(db, user_id, now).await?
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
    let (period_start, period_end) = period_bounds(&budget.period, now);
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

// While a request waits for the lock its member can change teams, or the budget can be taken away
// or stop being the one that limits them. It then starts over with the budget that does now.
pub async fn request_raise(
    state: &SharedState,
    user_id: Uuid,
) -> Result<BudgetRaiseRequestResponse, AuthError> {
    for _ in 0..RAISE_REQUEST_ATTEMPTS {
        let txn = state.database.begin().await.map_err(db_error)?;
        let department_id = raisable_budget_id(&txn, user_id).await?;
        let budget = lock_budget(&txn, department_id).await?;
        if raisable_budget_id(&txn, user_id).await? == department_id
            && let Some(budget) = budget
        {
            return notify_budget_savers(state, txn, user_id, department_id, budget).await;
        }
        txn.rollback().await.map_err(db_error)?;
    }
    Err(AuthError::DbConflict)
}

async fn raisable_budget_id<C: ConnectionTrait>(db: &C, user_id: Uuid) -> Result<Uuid, AuthError> {
    limiting_budget(db, user_id, Utc::now())
        .await?
        .map(|budget| budget.status.owner)
        .ok_or(AuthError::InvalidRequest { field: "budget" })
}

// Whoever asks first for a given amount tells the people who can change it, once.
async fn notify_budget_savers(
    state: &SharedState,
    txn: DatabaseTransaction,
    user_id: Uuid,
    department_id: Uuid,
    budget: RaisableBudget,
) -> Result<BudgetRaiseRequestResponse, AuthError> {
    let (period_start, _) = period_bounds(&budget.period, Utc::now());
    if last_requested_allocation(&txn, department_id, period_start).await? == Some(budget.allocated)
    {
        return Ok(BudgetRaiseRequestResponse {
            department_id,
            notified: 0,
            already_requested: true,
        });
    }
    let recipients = budget_saver_ids(&txn, department_id, budget.parent_id).await?;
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
) -> Result<Option<RaisableBudget>, AuthError> {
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
        .map(|row| {
            row.map(|(name, parent_id, allocated, period)| RaisableBudget {
                name,
                parent_id,
                allocated,
                period,
            })
        })
        .map_err(db_error)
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
