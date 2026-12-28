// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashSet, convert::Infallible, time::Duration};

use axum::response::sse::Event;
use chrono::{DateTime, Utc};
use futures_util::Stream;
use rust_decimal::Decimal;
use sea_orm::{
    ColumnTrait, ConnectionTrait, EntityTrait, JoinType, PaginatorTrait, QueryFilter, QuerySelect,
    RelationTrait, Set,
};
use serde_json::json;
use uuid::Uuid;

use crate::{
    auth::permissions::{PERMISSION_BUDGET_VIEW, split_permission_key},
    dto::notifications::NotificationDto,
    error::AppError,
    models::{
        departments, notifications, permissions, role_permissions, roles, user_role_assignments,
        users::{self, UserStatus},
    },
    services::{
        budget_allocation::{BudgetHealth, period_bounds, sum_child_allocations},
        chat_share_notifications::{Delivery, delivery},
    },
    state::SharedState,
};

const BUDGET_LOW_KIND: &str = "budget.low";
const BUDGET_EXHAUSTED_KIND: &str = "budget.exhausted";
// Lambda resets the execution environment when an invocation hits its timeout,
// so the stream ends on its own first.
const LAMBDA_STREAM_DEFAULT: Duration = Duration::from_secs(25);

#[derive(Clone, Debug)]
pub struct NotificationEvent {
    pub user_id: Uuid,
    pub notification: NotificationDto,
}

#[derive(Debug, sea_orm::FromQueryResult)]
struct DeptBudgetRow {
    pub name: String,
    #[sea_orm(from_alias = "budgetAllocated")]
    pub budget_allocated: Decimal,
    #[sea_orm(from_alias = "budgetAvailable")]
    pub budget_available: Decimal,
    #[sea_orm(from_alias = "budgetPeriod")]
    pub budget_period: departments::BudgetPeriod,
    #[sea_orm(from_alias = "actionOnExceed")]
    pub action_on_exceed: departments::ActionOnExceed,
}

pub fn to_notification_dto(model: &notifications::Model) -> NotificationDto {
    NotificationDto {
        id: model.id,
        department_id: model.department_id,
        kind: model.kind.clone(),
        title: model.title.clone(),
        body: model.body.clone(),
        payload: model.payload.clone(),
        period_start: model.period_start,
        created_at: model.created_at,
        read_at: model.read_at,
    }
}

pub async fn emit_budget_alerts(state: &SharedState, department_id: Uuid) -> Result<(), AppError> {
    let owners =
        crate::services::budget_allocation::budget_owner_ids(&state.database, department_id)
            .await
            .map_err(|error| {
                eprintln!("budget notification owner lookup failed: {error}");
                AppError::DbTimeout
            })?;
    for owner in owners {
        emit_department_budget_alert(state, owner).await?;
    }
    Ok(())
}

async fn emit_department_budget_alert(
    state: &SharedState,
    department_id: Uuid,
) -> Result<(), AppError> {
    let dept = departments::Entity::find()
        .select_only()
        .column(departments::Column::Name)
        .column(departments::Column::BudgetAllocated)
        .column(departments::Column::BudgetAvailable)
        .column(departments::Column::BudgetPeriod)
        .column(departments::Column::ActionOnExceed)
        .filter(departments::Column::Id.eq(department_id))
        .into_model::<DeptBudgetRow>()
        .one(&state.database)
        .await
        .map_err(|e| {
            eprintln!("department budget lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)?;

    let budget_available = dept.budget_available;
    let budget_allocated = dept.budget_allocated;
    let budget_distributed = sum_child_allocations(&state.database, department_id, None)
        .await
        .map_err(|e| {
            eprintln!("department child allocation lookup error: {e}");
            AppError::DbTimeout
        })?;
    let kind = match BudgetHealth::classify(budget_allocated, budget_distributed, budget_available)
    {
        BudgetHealth::Exhausted => BUDGET_EXHAUSTED_KIND,
        BudgetHealth::Low => BUDGET_LOW_KIND,
        BudgetHealth::Unlimited | BudgetHealth::Healthy => return Ok(()),
    };

    let now = Utc::now();
    let (period_start, _period_end) = period_bounds(&dept.budget_period, now);

    let existing = notifications::Entity::find()
        .filter(notifications::Column::DepartmentId.eq(department_id))
        .filter(notifications::Column::Kind.eq(kind))
        .filter(notifications::Column::PeriodStart.eq(period_start))
        .count(&state.database)
        .await
        .map_err(|e| {
            eprintln!("notification dedupe lookup error: {e}");
            AppError::DbTimeout
        })?;
    if existing > 0 {
        return Ok(());
    }

    let mut recipient_ids: HashSet<Uuid> = HashSet::new();

    let department_members = users::Entity::find()
        .select_only()
        .column(users::Column::Id)
        .filter(users::Column::DepartmentId.eq(department_id))
        .filter(users::Column::Status.eq(UserStatus::Active))
        .into_tuple::<Uuid>()
        .all(&state.database)
        .await
        .map_err(|e| {
            eprintln!("department members lookup error: {e}");
            AppError::DbTimeout
        })?;
    recipient_ids.extend(department_members);

    recipient_ids
        .extend(org_wide_permission_holders(&state.database, PERMISSION_BUDGET_VIEW).await?);

    let (title, body) = match kind {
        BUDGET_EXHAUSTED_KIND => (
            format!("Budget exhausted for {}", dept.name),
            "Department budget is exhausted for the current period.".to_string(),
        ),
        _ => (
            format!("Budget low for {}", dept.name),
            "The department has 20% or less of its own budget left for the current period."
                .to_string(),
        ),
    };

    let payload = json!({
        "department_id": department_id,
        "budget_allocated": budget_allocated.to_string(),
        "budget_available": budget_available.to_string(),
        "budget_distributed": budget_distributed.to_string(),
        "budget_period": dept.budget_period,
        "action_on_exceed": dept.action_on_exceed,
        "kind": kind,
    });

    deliver(
        state,
        recipient_ids,
        NotificationDraft {
            department_id: Some(department_id),
            kind: kind.to_string(),
            title,
            body,
            payload,
            period_start,
        },
    )
    .await
    .map(|_| ())
}

pub struct NotificationDraft {
    pub department_id: Option<Uuid>,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub payload: serde_json::Value,
    pub period_start: DateTime<Utc>,
}

pub async fn org_wide_permission_holders<C: ConnectionTrait>(
    db: &C,
    permission: &str,
) -> Result<Vec<Uuid>, AppError> {
    let Some((domain, action)) = split_permission_key(permission) else {
        return Ok(Vec::new());
    };
    user_role_assignments::Entity::find()
        .select_only()
        .column(user_role_assignments::Column::UserId)
        .distinct()
        .join(
            JoinType::InnerJoin,
            user_role_assignments::Relation::Users.def(),
        )
        .join(
            JoinType::InnerJoin,
            user_role_assignments::Relation::Roles.def(),
        )
        .join(JoinType::InnerJoin, roles::Relation::RolePermissions.def())
        .join(
            JoinType::InnerJoin,
            role_permissions::Relation::Permissions.def(),
        )
        .filter(user_role_assignments::Column::ScopeDepartmentId.is_null())
        .filter(permissions::Column::Domain.eq(domain))
        .filter(permissions::Column::Action.eq(action))
        .filter(users::Column::Status.eq(UserStatus::Active))
        .into_tuple::<Uuid>()
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("org-wide {permission} lookup error: {e}");
            AppError::DbTimeout
        })
}

pub async fn deliver(
    state: &SharedState,
    recipients: impl IntoIterator<Item = Uuid>,
    draft: NotificationDraft,
) -> Result<usize, AppError> {
    let events = insert_notifications(&state.database, recipients, &draft).await?;
    Ok(announce(state, events))
}

pub fn announce(state: &SharedState, events: Vec<NotificationEvent>) -> usize {
    let announced = events.len();
    for event in events {
        let _ = state.notification_hub.send(event);
    }
    announced
}

pub async fn insert_notifications<C: ConnectionTrait>(
    db: &C,
    recipients: impl IntoIterator<Item = Uuid>,
    draft: &NotificationDraft,
) -> Result<Vec<NotificationEvent>, AppError> {
    let created_at = Utc::now();
    let recipients = recipients.into_iter().collect::<HashSet<_>>();
    if recipients.is_empty() {
        return Ok(Vec::new());
    }
    let mut inserts = Vec::with_capacity(recipients.len());
    let mut events = Vec::with_capacity(recipients.len());
    for user_id in recipients {
        let id = Uuid::new_v4();
        inserts.push(notifications::ActiveModel {
            id: Set(id),
            user_id: Set(user_id),
            share_id: Set(None),
            department_id: Set(draft.department_id),
            kind: Set(draft.kind.clone()),
            title: Set(draft.title.clone()),
            body: Set(draft.body.clone()),
            payload: Set(draft.payload.clone()),
            period_start: Set(draft.period_start),
            created_at: Set(created_at),
            read_at: Set(None),
        });
        events.push(NotificationEvent {
            user_id,
            notification: NotificationDto {
                id,
                department_id: draft.department_id,
                kind: draft.kind.clone(),
                title: draft.title.clone(),
                body: draft.body.clone(),
                payload: draft.payload.clone(),
                period_start: draft.period_start,
                created_at,
                read_at: None,
            },
        });
    }
    notifications::Entity::insert_many(inserts)
        .exec(db)
        .await
        .map_err(|e| {
            eprintln!("notification insert error: {e}");
            AppError::DbTimeout
        })?;
    Ok(events)
}

fn stream_limit(configured: Option<&str>, on_lambda: bool) -> Option<Duration> {
    match configured.map(str::trim).map(str::parse::<u64>) {
        Some(Ok(0)) => None,
        Some(Ok(seconds)) => Some(Duration::from_secs(seconds)),
        _ if on_lambda => Some(LAMBDA_STREAM_DEFAULT),
        _ => None,
    }
}

// A limit too large to add to the clock means no limit, not a panic.
fn stream_deadline(
    now: tokio::time::Instant,
    limit: Option<Duration>,
) -> Option<tokio::time::Instant> {
    now.checked_add(limit?)
}

pub fn user_notification_stream(
    state: SharedState,
    user_id: Uuid,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let mut rx = state.notification_hub.subscribe();
    let limit = stream_limit(
        std::env::var("NOTIFICATIONS_STREAM_MAX_SECONDS")
            .ok()
            .as_deref(),
        std::env::var_os("AWS_LAMBDA_FUNCTION_NAME").is_some(),
    );
    let deadline = stream_deadline(tokio::time::Instant::now(), limit);
    async_stream::stream! {
        loop {
            let received = match deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(received) => received,
                    Err(_) => break,
                },
                None => rx.recv().await,
            };
            match received {
                Ok(event) => match delivery(&state, &event, user_id).await {
                    Delivery::Send => {
                        let data = serde_json::to_string(&event.notification)
                            .unwrap_or_else(|_| "{}".to_string());
                        yield Ok(Event::default().event("notification").data(data));
                    }
                    Delivery::Skip => continue,
                    Delivery::Close => break,
                },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_limit_is_unbounded_off_lambda_and_bounded_on_lambda() {
        assert_eq!(stream_limit(None, false), None);
        assert_eq!(stream_limit(None, true), Some(LAMBDA_STREAM_DEFAULT));
        assert_eq!(
            stream_limit(Some("75"), true),
            Some(Duration::from_secs(75))
        );
        assert_eq!(
            stream_limit(Some(" 40 "), false),
            Some(Duration::from_secs(40))
        );
        assert_eq!(stream_limit(Some("0"), true), None);
        assert_eq!(
            stream_limit(Some("soon"), true),
            Some(LAMBDA_STREAM_DEFAULT)
        );
        assert_eq!(stream_limit(Some("-5"), false), None);
    }

    #[test]
    fn an_unrepresentable_deadline_means_no_deadline() {
        let now = tokio::time::Instant::now();
        assert_eq!(stream_deadline(now, None), None);
        assert_eq!(
            stream_deadline(now, Some(Duration::from_secs(75))),
            Some(now + Duration::from_secs(75))
        );
        let huge = stream_limit(Some(&u64::MAX.to_string()), true);
        assert_eq!(huge, Some(Duration::from_secs(u64::MAX)));
        assert_eq!(stream_deadline(now, huge), None);
    }
}
