// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

//! The signed-in user's own department budget, for the chat composer's usage meter.
//!
//! This only ever reports the caller's own governing department budget — never anyone else's — so
//! it needs no permission beyond a valid session, like `/me/usage`. Every figure is composed from
//! the same services the chat stream's budget gate uses (`get_department_budget_status`,
//! `department_funds`, `BudgetHealth`, `period_bounds`), so what the meter shows is exactly what the
//! stream enforces: the "paused" state here is the same block that refuses the next message.

use std::collections::HashSet;

use chrono::Utc;
use rust_decimal::{Decimal, prelude::ToPrimitive};
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter, QuerySelect,
};
use uuid::Uuid;

use crate::{
    auth::{error::AuthError, permissions::PERMISSION_BUDGET_ALLOCATE},
    dto::me::{BudgetRaiseRequestResponse, BudgetStatusLevel, MyBudgetStatus},
    models::{
        departments::{self, ActionOnExceed, BudgetPeriod},
        notifications, users,
    },
    services::{
        budget_allocation::{
            BudgetHealth, DepartmentBudgetStatus, budget_owner_ids, department_funds,
            get_department_budget_status, period_bounds,
        },
        department_helpers::load_department_admin_ids_map,
        notifications::{NotificationDraft, deliver, org_wide_permission_holders},
    },
    state::SharedState,
};

/// Notification kind for a budget-raise request, deduplicated per department per period like the
/// `budget.low` / `budget.exhausted` alerts.
const BUDGET_RAISE_REQUESTED_KIND: &str = "budget.raise_requested";

fn db_err(e: sea_orm::DbErr) -> AuthError {
    eprintln!("me budget error: {e}");
    AuthError::DbTimeout
}

// Notification delivery reports failures as `AppError`; the chat UI only needs to know the request
// could not be completed right now.
fn app_err(e: crate::error::AppError) -> AuthError {
    eprintln!("me budget notify error: {e:?}");
    AuthError::DbTimeout
}

/// The governing department budget for a user: where it is owned, its period, and the live status
/// the budget gate would compute. `None` when the user has no department or no configured budget.
struct GoverningBudget {
    owner_id: Uuid,
    name: String,
    period: BudgetPeriod,
    status: DepartmentBudgetStatus,
    distributed: Decimal,
}

/// The `BudgetStatusLevel` for a health reading. `Unlimited` cannot occur here — callers resolve a
/// governing budget only when an allocation is set — so it maps to the on-track default.
pub(crate) fn status_level(health: BudgetHealth) -> BudgetStatusLevel {
    match health {
        BudgetHealth::Exhausted => BudgetStatusLevel::Exhausted,
        BudgetHealth::Low => BudgetStatusLevel::Low,
        BudgetHealth::Healthy | BudgetHealth::Unlimited => BudgetStatusLevel::OnTrack,
    }
}

/// Whether new messages are paused: the budget is exhausted and blocks, or a department above has
/// used up a budget that blocks. Matches the chat stream's gate.
pub(crate) fn is_blocked(
    health: BudgetHealth,
    action_on_exceed: &ActionOnExceed,
    blocked_from_above: bool,
) -> bool {
    blocked_from_above
        || (health == BudgetHealth::Exhausted && *action_on_exceed == ActionOnExceed::Block)
}

fn to_usd(amount: Decimal) -> f32 {
    amount.to_f32().unwrap_or(0.0)
}

async fn resolve(
    db: &DatabaseConnection,
    user_id: Uuid,
) -> Result<Option<GoverningBudget>, AuthError> {
    // The spending department is the one charged on each turn — the same lookup the gate refreshes
    // through `refresh_spender_budget`.
    let department_id = match users::Entity::find_by_id(user_id)
        .select_only()
        .column(users::Column::DepartmentId)
        .into_tuple::<Option<Uuid>>()
        .one(db)
        .await
        .map_err(db_err)?
    {
        Some(department_id) => department_id,
        None => return Ok(None),
    };
    let Some(department_id) = department_id else {
        return Ok(None);
    };

    let owners = budget_owner_ids(db, department_id).await.map_err(db_err)?;
    let Some(&owner_id) = owners.first() else {
        return Ok(None);
    };

    // The live status as the gate sees it: owner allocation, available after this period's spend,
    // the block action, and whether a department above has already blocked the whole subtree.
    let status = get_department_budget_status(db, department_id, Decimal::ZERO)
        .await
        .map_err(db_err)?;
    if status.allocated <= Decimal::ZERO {
        // No allocation on the governing department ⇒ unlimited. The meter shows spend only.
        return Ok(None);
    }

    let funds = department_funds(db, owner_id).await.map_err(db_err)?;
    let (name, period) = departments::Entity::find_by_id(owner_id)
        .select_only()
        .column(departments::Column::Name)
        .column(departments::Column::BudgetPeriod)
        .into_tuple::<(String, BudgetPeriod)>()
        .one(db)
        .await
        .map_err(db_err)?
        .ok_or(AuthError::ResourceNotFound)?;

    Ok(Some(GoverningBudget {
        owner_id,
        name,
        period,
        status,
        distributed: funds.distributed,
    }))
}

/// `GET /me/budget`: the caller's own department budget status, or `{ configured: false }`.
pub async fn load(db: &DatabaseConnection, user_id: Uuid) -> Result<MyBudgetStatus, AuthError> {
    let Some(budget) = resolve(db, user_id).await? else {
        return Ok(MyBudgetStatus {
            configured: false,
            department_id: None,
            department_name: None,
            period: None,
            period_start: None,
            period_end: None,
            limit: None,
            spent: None,
            remaining: None,
            used_ratio: None,
            status: None,
            action_on_exceed: None,
            blocked: false,
        });
    };

    let allocated = budget.status.allocated;
    let available = budget.status.available;
    let spent = (allocated - available).max(Decimal::ZERO);
    let health = BudgetHealth::classify(allocated, budget.distributed, available);
    let (period_start, period_end) = period_bounds(&budget.period, Utc::now());

    Ok(MyBudgetStatus {
        configured: true,
        department_id: Some(budget.owner_id),
        department_name: Some(budget.name),
        period: Some(budget.period),
        period_start: Some(period_start),
        period_end: Some(period_end),
        limit: Some(to_usd(allocated)),
        spent: Some(to_usd(spent)),
        remaining: Some(to_usd(available)),
        used_ratio: Some((spent / allocated).to_f32().unwrap_or(0.0)),
        status: Some(status_level(health)),
        action_on_exceed: Some(budget.status.action_on_exceed),
        blocked: is_blocked(
            health,
            &budget.status.action_on_exceed,
            budget.status.blocked_from_above,
        ),
    })
}

/// `POST /me/budget/raise-request`: ask the people who can raise this department's budget to do so.
/// Deduplicated per department per period, so one alert reaches the budget administrators however
/// many members ask. Fails with a 400 when there is no budget to raise.
pub async fn request_raise(
    state: &SharedState,
    user_id: Uuid,
) -> Result<BudgetRaiseRequestResponse, AuthError> {
    let db = &state.database;
    let Some(budget) = resolve(db, user_id).await? else {
        return Err(AuthError::InvalidRequest { field: "budget" });
    };
    let owner_id = budget.owner_id;
    let (period_start, _) = period_bounds(&budget.period, Utc::now());

    let already = notifications::Entity::find()
        .filter(notifications::Column::DepartmentId.eq(owner_id))
        .filter(notifications::Column::Kind.eq(BUDGET_RAISE_REQUESTED_KIND))
        .filter(notifications::Column::PeriodStart.eq(period_start))
        .count(db)
        .await
        .map_err(db_err)?;
    if already > 0 {
        return Ok(BudgetRaiseRequestResponse {
            department_id: owner_id,
            notified: 0,
            already_requested: true,
        });
    }

    // Whoever can raise the budget: org-wide allocators plus the owner department's own admins.
    let mut recipients: HashSet<Uuid> = org_wide_permission_holders(db, PERMISSION_BUDGET_ALLOCATE)
        .await
        .map_err(app_err)?
        .into_iter()
        .collect();
    let admins = load_department_admin_ids_map(db, &[owner_id]).await?;
    recipients.extend(admins.get(&owner_id).into_iter().flatten().copied());

    let notified = deliver(
        state,
        recipients,
        NotificationDraft {
            department_id: Some(owner_id),
            kind: BUDGET_RAISE_REQUESTED_KIND.to_string(),
            title: format!("Budget raise requested for {}", budget.name),
            body: "A member asked to raise this department's budget for the current period."
                .to_string(),
            payload: serde_json::json!({
                "department_id": owner_id,
                "requested_by": user_id,
                "budget_period": budget.period,
                "kind": BUDGET_RAISE_REQUESTED_KIND,
            }),
            period_start,
        },
    )
    .await
    .map_err(app_err)?;

    Ok(BudgetRaiseRequestResponse {
        department_id: owner_id,
        notified,
        already_requested: false,
    })
}

#[cfg(test)]
mod tests {
    use super::{is_blocked, status_level};
    use crate::{
        dto::me::BudgetStatusLevel, models::departments::ActionOnExceed,
        services::budget_allocation::BudgetHealth,
    };

    #[test]
    fn health_maps_to_the_meter_level() {
        assert_eq!(
            status_level(BudgetHealth::Healthy),
            BudgetStatusLevel::OnTrack
        );
        assert_eq!(status_level(BudgetHealth::Low), BudgetStatusLevel::Low);
        assert_eq!(
            status_level(BudgetHealth::Exhausted),
            BudgetStatusLevel::Exhausted
        );
        // Unlimited never reaches the meter (resolved away as unconfigured); defaults to on track.
        assert_eq!(
            status_level(BudgetHealth::Unlimited),
            BudgetStatusLevel::OnTrack
        );
    }

    #[test]
    fn only_an_exhausted_blocking_budget_pauses_messages() {
        assert!(is_blocked(
            BudgetHealth::Exhausted,
            &ActionOnExceed::Block,
            false
        ));
        assert!(!is_blocked(
            BudgetHealth::Exhausted,
            &ActionOnExceed::Warn,
            false
        ));
        assert!(!is_blocked(
            BudgetHealth::Low,
            &ActionOnExceed::Block,
            false
        ));
        assert!(!is_blocked(
            BudgetHealth::Healthy,
            &ActionOnExceed::Block,
            false
        ));
    }

    #[test]
    fn a_blocking_department_above_pauses_messages_whatever_the_own_action() {
        // Even when the user's own department only warns, an ancestor block still pauses.
        assert!(is_blocked(
            BudgetHealth::Healthy,
            &ActionOnExceed::Warn,
            true
        ));
        assert!(is_blocked(BudgetHealth::Low, &ActionOnExceed::Warn, true));
    }
}
