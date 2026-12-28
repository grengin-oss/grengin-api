// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use rust_decimal::Decimal;
use sea_orm::{ColumnTrait, ConnectionTrait, DatabaseTransaction, QueryFilter};
use uuid::Uuid;

use crate::{
    auth::{error::AuthError, permissions::PERMISSION_DEPARTMENTS_MANAGE},
    dto::admin_department::{
        DepartmentCreate, DepartmentModelKey, DepartmentRow, DepartmentUpdate,
    },
    models::departments::{self, ActionOnExceed, BudgetPeriod},
    services::{
        authorization::{AuthorizationService, PermissionScopeMode},
        budget_allocation::{blocking_budgets_losing_spending, requested_budget_allocation},
        department_access::{
            BudgetSettings, budget_change_requires_allocate, department_parent,
            ensure_budget_change_allowed, ensure_budget_save_allowed, ensure_reparent_allowed,
        },
        department_helpers::{
            DepartmentAdminChanges, build_ltree_path, departments_base_select,
            ensure_allocation_covers_children, ensure_allocation_fits_parent,
            ensure_department_move_allowed, ensure_parent_outside_subtree,
            plan_department_admin_sync, plan_new_department_admins,
        },
        department_policies::{
            ensure_retention_days_positive, load_allowed_models_map,
            validate_allowed_models_subset, validate_retention_days,
        },
    },
};

pub struct NewDepartmentPlan {
    pub path: String,
    pub depth: i32,
    pub admin_changes: DepartmentAdminChanges,
}

pub struct DepartmentUpdatePlan {
    pub name: String,
    pub description: String,
    pub parent_id: Option<Uuid>,
    pub parent_changed: bool,
    pub budget_allocated: Decimal,
    pub budget_period: BudgetPeriod,
    pub action_on_exceed: ActionOnExceed,
    pub retention_days: Option<i32>,
    pub admin_changes: Option<DepartmentAdminChanges>,
}

// The checks use the transaction's own connection: asking the pool for another one while holding
// this one can leave every request waiting for the others. They run before anything is written, so
// committing after a refusal keeps its audit event, which a rollback would undo, and nothing else.
pub async fn settle_checks<T>(
    txn: DatabaseTransaction,
    checked: Result<T, AuthError>,
) -> Result<(DatabaseTransaction, T), AuthError> {
    match checked {
        Ok(value) => Ok((txn, value)),
        Err(refusal) => {
            if let Err(e) = txn.commit().await {
                eprintln!("department refusal commit error: {e}");
            }
            Err(refusal)
        }
    }
}

async fn load_department(
    txn: &DatabaseTransaction,
    department_id: Uuid,
) -> Result<DepartmentRow, AuthError> {
    departments_base_select()
        .filter(departments::Column::Id.eq(department_id))
        .into_model::<DepartmentRow>()
        .one(txn)
        .await
        .map_err(|e| {
            eprintln!("db error: {e}");
            AuthError::DbTimeout
        })?
        .ok_or(AuthError::DbNotFound)
}

async fn ensure_models_allowed(
    txn: &DatabaseTransaction,
    parent_id: Option<Uuid>,
    models: &[DepartmentModelKey],
) -> Result<(), AuthError> {
    validate_allowed_models_subset(txn, parent_id, models)
        .await
        .map_err(|e| {
            eprintln!("allowed models validation error: {e}");
            AuthError::DbConflict
        })
}

async fn ensure_current_models_allowed(
    txn: &DatabaseTransaction,
    parent_id: Option<Uuid>,
    department_id: Uuid,
) -> Result<(), AuthError> {
    let current = load_allowed_models_map(txn, &[department_id])
        .await
        .map_err(|e| {
            eprintln!("allowed models load error: {e}");
            AuthError::DbTimeout
        })?
        .remove(&department_id)
        .unwrap_or_default();
    ensure_models_allowed(txn, parent_id, &current).await
}

async fn ensure_retention_allowed(
    txn: &DatabaseTransaction,
    parent_id: Option<Uuid>,
    retention_days: Option<i32>,
) -> Result<(), AuthError> {
    validate_retention_days(txn, parent_id, retention_days)
        .await
        .map_err(|e| {
            eprintln!("retention_days validation error: {e}");
            AuthError::DbConflict
        })
}

// Taking spending out of a budget raises what is left of it, so it needs the right to raise that
// budget. One that is used up has to be raised openly first, whoever moves the department.
async fn ensure_spending_may_leave(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    department_id: Uuid,
    new_parent_id: Uuid,
    allocated: Decimal,
) -> Result<(), AuthError> {
    let losing = blocking_budgets_losing_spending(txn, department_id, new_parent_id, allocated)
        .await
        .map_err(|e| {
            eprintln!("department move spending error: {e}");
            AuthError::DbTimeout
        })?;
    for budget in &losing {
        ensure_budget_change_allowed(txn, actor_id, budget.department, budget.allocator).await?;
    }
    if losing.iter().any(|budget| budget.lifts_block) {
        return Err(AuthError::MoveReopensBudget);
    }
    Ok(())
}

// A department that moves away hands its reserved share back to its old parent, as lowering its
// allocation would, so it needs the same right there.
async fn ensure_share_may_return(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    dept: &DepartmentRow,
) -> Result<(), AuthError> {
    match dept.parent_id {
        Some(old_parent) if dept.budget_allocated > Decimal::ZERO => {
            ensure_budget_change_allowed(txn, actor_id, dept.id, Some(old_parent)).await
        }
        _ => Ok(()),
    }
}

// Deleting a funded team hands its share back to its parent, and a top-level one leaves its
// members without any limit, so it takes the same right as changing that budget.
pub async fn ensure_budget_may_close(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    department_id: Uuid,
) -> Result<(), AuthError> {
    let dept = load_department(txn, department_id).await?;
    if dept.budget_allocated > Decimal::ZERO {
        ensure_budget_change_allowed(txn, actor_id, dept.id, dept.parent_id).await?;
    }
    Ok(())
}

// Whoever may set a department's budget may do so without managing the department, but the same
// update can then change nothing else.
pub async fn ensure_department_update_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    department_id: Uuid,
    req: &DepartmentUpdate,
) -> Result<(), AuthError> {
    if sets_only_budget(req)
        && !AuthorizationService::new(db)
            .user_has_permission(
                actor_id,
                PERMISSION_DEPARTMENTS_MANAGE,
                Some(department_id),
                PermissionScopeMode::RequireOrgWide,
            )
            .await?
    {
        let parent_id = department_parent(db, department_id).await?;
        return ensure_budget_save_allowed(db, actor_id, department_id, parent_id).await;
    }
    ensure_manageable(db, actor_id, Some(department_id)).await
}

// Names every field, so a new one can't be added without deciding here who may change it.
fn sets_only_budget(req: &DepartmentUpdate) -> bool {
    let DepartmentUpdate {
        name,
        description,
        parent_id,
        admin_ids,
        budget_allocated,
        budget_period,
        action_on_exceed,
        retention_days,
        allowed_models,
    } = req;
    let sets_budget =
        budget_allocated.is_some() || budget_period.is_some() || action_on_exceed.is_some();
    let sets_anything_else = name.is_some()
        || description.is_some()
        || parent_id.is_some()
        || admin_ids.is_some()
        || retention_days.is_some()
        || allowed_models.is_some();
    sets_budget && !sets_anything_else
}

// Rights are checked again here because a concurrent move, waited for on the hierarchy lock, can
// have put the department outside the actor's scope.
async fn ensure_manageable<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    department_id: Option<Uuid>,
) -> Result<(), AuthError> {
    AuthorizationService::new(db)
        .ensure_permission(
            actor_id,
            PERMISSION_DEPARTMENTS_MANAGE,
            department_id,
            PermissionScopeMode::RequireOrgWide,
            department_id,
        )
        .await
}

pub async fn check_new_department(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    id: Uuid,
    req: &DepartmentCreate,
    requested_admin_ids: &[Uuid],
    assign_creator: bool,
) -> Result<NewDepartmentPlan, AuthError> {
    ensure_manageable(txn, actor_id, req.parent_id).await?;
    if let Some(models) = req.allowed_models.as_deref() {
        ensure_models_allowed(txn, req.parent_id, models).await?;
    }
    ensure_retention_days_positive(req.retention_days)?;
    ensure_retention_allowed(txn, req.parent_id, req.retention_days).await?;

    let (parent_path, depth) = match req.parent_id {
        Some(parent_id) => {
            let parent = load_department(txn, parent_id).await?;
            (Some(parent.path), parent.depth + 1)
        }
        None => (None, 0),
    };
    let path = build_ltree_path(parent_path.as_deref(), id)?;
    if depth > 9 {
        return Err(AuthError::ServiceTemporarilyUnavailable);
    }
    let admin_changes = plan_new_department_admins(
        txn,
        actor_id,
        id,
        &path,
        requested_admin_ids,
        assign_creator,
    )
    .await?;
    Ok(NewDepartmentPlan {
        path,
        depth,
        admin_changes,
    })
}

pub async fn check_department_update(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    department_id: Uuid,
    req: &DepartmentUpdate,
) -> Result<DepartmentUpdatePlan, AuthError> {
    ensure_department_update_allowed(txn, actor_id, department_id, req).await?;
    let dept = load_department(txn, department_id).await?;

    let parent_id = req.parent_id.or(dept.parent_id);
    let parent_changed = parent_id != dept.parent_id;
    let budget_period = req.budget_period.unwrap_or(dept.budget_period);
    let action_on_exceed = req.action_on_exceed.unwrap_or(dept.action_on_exceed);
    ensure_retention_days_positive(req.retention_days)?;
    let retention_days = req.retention_days.or(dept.retention_days);
    let budget_allocated = match req.budget_allocated {
        Some(value) => requested_budget_allocation(value)?,
        None => dept.budget_allocated,
    };

    if parent_changed {
        ensure_reparent_allowed(txn, actor_id, department_id, parent_id).await?;
        ensure_parent_outside_subtree(txn, department_id, parent_id).await?;
    }
    if budget_change_requires_allocate(
        &BudgetSettings {
            allocated: dept.budget_allocated,
            period: dept.budget_period,
            action_on_exceed: dept.action_on_exceed,
        },
        &BudgetSettings {
            allocated: budget_allocated,
            period: budget_period,
            action_on_exceed,
        },
        parent_changed,
    ) {
        ensure_budget_save_allowed(txn, actor_id, department_id, parent_id).await?;
    }

    if (req.parent_id.is_some() || req.budget_allocated.is_some())
        && let Some(parent_id) = parent_id
    {
        ensure_allocation_fits_parent(txn, parent_id, dept.id, budget_allocated).await?;
    }
    if req.budget_allocated.is_some() {
        ensure_allocation_covers_children(txn, dept.id, budget_allocated).await?;
    }
    if parent_changed && parent_id.is_some() {
        ensure_share_may_return(txn, actor_id, &dept).await?;
    }
    // Funding a team takes its spending out of its parent's shared part just as a move does.
    if (parent_changed || budget_allocated != dept.budget_allocated)
        && let Some(parent_id) = parent_id
    {
        ensure_spending_may_leave(txn, actor_id, dept.id, parent_id, budget_allocated).await?;
    }

    if let Some(models) = req.allowed_models.as_deref() {
        ensure_models_allowed(txn, parent_id, models).await?;
    } else if parent_changed {
        ensure_current_models_allowed(txn, parent_id, department_id).await?;
    }
    ensure_retention_allowed(txn, parent_id, retention_days).await?;

    let admin_changes = match req.admin_ids.as_deref() {
        Some(admin_ids) => {
            Some(plan_department_admin_sync(txn, actor_id, department_id, admin_ids).await?)
        }
        None => None,
    };
    Ok(DepartmentUpdatePlan {
        name: req.name.clone().unwrap_or(dept.name),
        description: req.description.clone().unwrap_or(dept.description),
        parent_id,
        parent_changed,
        budget_allocated,
        budget_period,
        action_on_exceed,
        retention_days,
        admin_changes,
    })
}

pub async fn check_department_move(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    department_id: Uuid,
    new_parent_id: Uuid,
) -> Result<(), AuthError> {
    ensure_department_move_allowed(txn, actor_id, department_id, new_parent_id).await?;
    let dept = load_department(txn, department_id).await?;
    load_department(txn, new_parent_id).await?;

    ensure_current_models_allowed(txn, Some(new_parent_id), department_id).await?;
    ensure_retention_allowed(txn, Some(new_parent_id), dept.retention_days).await?;

    let budget = BudgetSettings {
        allocated: dept.budget_allocated,
        period: dept.budget_period,
        action_on_exceed: dept.action_on_exceed,
    };
    if budget_change_requires_allocate(&budget, &budget, true) {
        ensure_budget_change_allowed(txn, actor_id, department_id, Some(new_parent_id)).await?;
    }
    if dept.budget_allocated > Decimal::ZERO {
        ensure_allocation_fits_parent(txn, new_parent_id, dept.id, dept.budget_allocated).await?;
    }
    ensure_share_may_return(txn, actor_id, &dept).await?;
    ensure_spending_may_leave(txn, actor_id, dept.id, new_parent_id, dept.budget_allocated).await
}
