// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::error::AuthError,
    dto::admin_department_budget::MonthlyBudgetSummaryDto,
    handlers::admin_department_budgets::departments_budget_select,
    models::{
        departments::{self, ActionOnExceed, BudgetPeriod},
        usage_logs,
    },
};
use chrono::{DateTime, Datelike, TimeZone, Utc, Weekday};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect,
    sea_query::Expr,
};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

struct BudgetNode {
    parent: Option<Uuid>,
    allocated: Decimal,
    period: BudgetPeriod,
    action_on_exceed: ActionOnExceed,
}

impl BudgetNode {
    fn is_monthly_budget(&self) -> bool {
        self.period == BudgetPeriod::Monthly && self.allocated > Decimal::ZERO
    }
}

async fn load_budget_nodes<C: ConnectionTrait>(
    db: &C,
) -> Result<HashMap<Uuid, BudgetNode>, sea_orm::DbErr> {
    let rows = departments::Entity::find()
        .select_only()
        .column(departments::Column::Id)
        .column(departments::Column::ParentId)
        .column(departments::Column::BudgetAllocated)
        .column(departments::Column::BudgetPeriod)
        .column(departments::Column::ActionOnExceed)
        .into_tuple::<(Uuid, Option<Uuid>, Decimal, BudgetPeriod, ActionOnExceed)>()
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(id, parent, allocated, period, action_on_exceed)| {
            (
                id,
                BudgetNode {
                    parent,
                    allocated,
                    period,
                    action_on_exceed,
                },
            )
        })
        .collect())
}

// The department whose budget this one spends from, then every funded department above it. Without
// any budget on the way up, that is the topmost department, whose zero allocation means unlimited.
pub async fn budget_owner_ids(
    db: &DatabaseConnection,
    id: Uuid,
) -> Result<Vec<Uuid>, sea_orm::DbErr> {
    budget_owners(&load_budget_nodes(db).await?, id)
}

fn budget_owners(
    nodes: &HashMap<Uuid, BudgetNode>,
    mut id: Uuid,
) -> Result<Vec<Uuid>, sea_orm::DbErr> {
    let mut seen = HashSet::new();
    let mut owners = Vec::new();
    loop {
        if !seen.insert(id) {
            return Err(sea_orm::DbErr::Custom(
                "cyclic department budget hierarchy".into(),
            ));
        }
        let node = nodes
            .get(&id)
            .ok_or_else(|| sea_orm::DbErr::Custom("department budget not found".into()))?;
        if node.allocated > Decimal::ZERO {
            owners.push(id);
        }
        match node.parent {
            Some(parent) => id = parent,
            None if owners.is_empty() => return Ok(vec![id]),
            None => return Ok(owners),
        }
    }
}

// A funded child spends its reserved allocation; unfunded children share this budget.
fn budget_spending_members(nodes: &HashMap<Uuid, BudgetNode>, root: Uuid) -> HashSet<Uuid> {
    descend(nodes, root, |node| node.allocated <= Decimal::ZERO)
}

fn descend(
    nodes: &HashMap<Uuid, BudgetNode>,
    root: Uuid,
    follow: impl Fn(&BudgetNode) -> bool,
) -> HashSet<Uuid> {
    let mut included = HashSet::from([root]);
    let mut pending = vec![root];
    while let Some(parent) = pending.pop() {
        for (&id, node) in nodes {
            if node.parent == Some(parent) && follow(node) && included.insert(id) {
                pending.push(id);
            }
        }
    }
    included
}

// A negative allocation would be counted as funds handed back to the parent, raising what the
// parent and its other children can spend and lifting a block on the parent.
pub fn requested_budget_allocation(value: f32) -> Result<Decimal, AuthError> {
    if value < 0.0 {
        return Err(AuthError::InvalidRequest {
            field: "budget_allocated",
        });
    }
    Decimal::from_f32_retain(value).ok_or(AuthError::ServiceTemporarilyUnavailable)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetHealth {
    Unlimited,
    Healthy,
    Low,
    Exhausted,
}

impl BudgetHealth {
    // budgetAllocated is NOT NULL DEFAULT 0, so zero is how "no budget configured" is stored.
    pub fn is_exhausted(allocated: Decimal, available: Decimal) -> bool {
        allocated > Decimal::ZERO && available <= Decimal::ZERO
    }

    // budgetAvailable already excludes what was handed to child departments, so "low" is measured
    // against the share the department kept for itself.
    pub fn classify(allocated: Decimal, distributed: Decimal, available: Decimal) -> Self {
        if allocated <= Decimal::ZERO {
            Self::Unlimited
        } else if Self::is_exhausted(allocated, available) {
            Self::Exhausted
        } else if available <= (allocated - distributed) * Decimal::new(2, 1) {
            Self::Low
        } else {
            Self::Healthy
        }
    }
}

pub fn period_bounds(
    period: &departments::BudgetPeriod,
    now: DateTime<Utc>,
) -> (DateTime<Utc>, DateTime<Utc>) {
    match period {
        departments::BudgetPeriod::Daily => {
            let start = Utc
                .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
                .unwrap();
            (start, start + chrono::Duration::days(1))
        }
        departments::BudgetPeriod::Weekly => {
            let today0 = Utc
                .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
                .unwrap();
            let days_from_monday = match today0.weekday() {
                Weekday::Mon => 0,
                Weekday::Tue => 1,
                Weekday::Wed => 2,
                Weekday::Thu => 3,
                Weekday::Fri => 4,
                Weekday::Sat => 5,
                Weekday::Sun => 6,
            };
            let start = today0 - chrono::Duration::days(days_from_monday);
            (start, start + chrono::Duration::days(7))
        }
        departments::BudgetPeriod::Monthly => {
            let start = Utc
                .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
                .unwrap();
            let (ny, nm) = if now.month() == 12 {
                (now.year() + 1, 1)
            } else {
                (now.year(), now.month() + 1)
            };
            let end = Utc.with_ymd_and_hms(ny, nm, 1, 0, 0, 0).unwrap();
            (start, end)
        }
        departments::BudgetPeriod::Yearly => {
            let start = Utc.with_ymd_and_hms(now.year(), 1, 1, 0, 0, 0).unwrap();
            let end = Utc.with_ymd_and_hms(now.year() + 1, 1, 1, 0, 0, 0).unwrap();
            (start, end)
        }
    }
}

pub async fn sum_child_allocations<C: ConnectionTrait>(
    db: &C,
    parent_id: Uuid,
    exclude_child: Option<Uuid>,
) -> Result<Decimal, sea_orm::DbErr> {
    let mut q = departments_budget_select()
        .filter(departments::Column::ParentId.eq(parent_id))
        .select_only()
        .column_as(
            Expr::col(departments::Column::BudgetAllocated).sum(),
            "sum_alloc",
        );

    if let Some(excl) = exclude_child {
        q = q.filter(departments::Column::Id.ne(excl));
    }

    let sum: Option<Decimal> = q.into_tuple::<Option<Decimal>>().one(db).await?.flatten();
    Ok(sum.unwrap_or(Decimal::ZERO))
}

pub async fn sum_department_cost_in_range(
    db: &DatabaseConnection,
    dept_id: Uuid,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Decimal, sea_orm::DbErr> {
    let members = budget_spending_members(&load_budget_nodes(db).await?, dept_id);
    sum_spending_cost(db, members, start, end).await
}

// A share handed down is part of the budget above it, so only the topmost monthly budget of each
// tree counts, together with everything spent below it, whatever period those shares run on.
pub async fn monthly_budget_summary(
    db: &DatabaseConnection,
) -> Result<MonthlyBudgetSummaryDto, sea_orm::DbErr> {
    let (period_start, period_end) = period_bounds(&BudgetPeriod::Monthly, Utc::now());
    let nodes = load_budget_nodes(db).await?;
    let topmost = topmost_monthly_budgets(&nodes);
    let total_allocated: Decimal = topmost.iter().map(|id| nodes[id].allocated).sum();
    let members = topmost
        .iter()
        .flat_map(|&id| descend(&nodes, id, |_| true))
        .collect();
    let total_used = sum_spending_cost(db, members, period_start, period_end).await?;
    Ok(MonthlyBudgetSummaryDto {
        total_allocated: total_allocated.to_f64().unwrap_or_default(),
        total_used: total_used.to_f64().unwrap_or_default(),
        used_ratio: used_ratio(total_used, total_allocated).unwrap_or_default(),
        department_count: nodes
            .values()
            .filter(|node| node.is_monthly_budget())
            .count(),
        period_start,
        period_end,
    })
}

fn topmost_monthly_budgets(nodes: &HashMap<Uuid, BudgetNode>) -> Vec<Uuid> {
    let has_monthly_above = |id: &Uuid| {
        let mut seen = HashSet::from([*id]);
        let mut above = nodes[id].parent;
        while let Some(parent) = above.filter(|parent| seen.insert(*parent)) {
            let Some(node) = nodes.get(&parent) else {
                return false;
            };
            if node.is_monthly_budget() {
                return true;
            }
            above = node.parent;
        }
        false
    };
    nodes
        .iter()
        .filter(|(id, node)| node.is_monthly_budget() && !has_monthly_above(id))
        .map(|(&id, _)| id)
        .collect()
}

// How much of a budget is used, from 0 to 1. None when there is nothing to spend.
pub fn used_ratio(used: Decimal, limit: Decimal) -> Option<f64> {
    (limit > Decimal::ZERO)
        .then(|| (used / limit).clamp(Decimal::ZERO, Decimal::ONE).to_f64())
        .flatten()
}

pub async fn sum_parent_cost_after_allocation<C: ConnectionTrait>(
    db: &C,
    parent: Uuid,
    child: Uuid,
    allocated: Decimal,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Decimal, sea_orm::DbErr> {
    let mut nodes = load_budget_nodes(db).await?;
    let members = spending_members_after_allocation(&mut nodes, parent, child, allocated);
    sum_spending_cost(db, members, start, end).await
}

pub struct BudgetLosingSpending {
    pub department: Uuid,
    pub allocator: Option<Uuid>,
    pub lifts_block: bool,
}

// Spending follows a department to its new parent, so moving it away gives the budgets it leaves
// that much more to spend in this period. Moving it under a funded team of the same budget does
// too: its spending then uses up that team's reserved share instead of the shared part. That only
// divides the budget differently, so whoever sets its shares may do it; anything else needs the
// right to raise the budget. Budgets that only warn have no limit to protect.
pub async fn blocking_budgets_losing_spending<C: ConnectionTrait>(
    db: &C,
    department: Uuid,
    new_parent: Uuid,
    allocated: Decimal,
) -> Result<Vec<BudgetLosingSpending>, sea_orm::DbErr> {
    let before = load_budget_nodes(db).await?;
    let mut after = load_budget_nodes(db).await?;
    if let Some(node) = after.get_mut(&department) {
        node.parent = Some(new_parent);
        node.allocated = allocated;
    }
    let now = Utc::now();
    let mut losing = Vec::new();
    for owner in budget_owners(&before, department)? {
        let node = &before[&owner];
        if owner == department
            || node.allocated <= Decimal::ZERO
            || node.action_on_exceed != ActionOnExceed::Block
        {
            continue;
        }
        let old = spending_of(db, &before, owner, now).await?;
        let new = spending_of(db, &after, owner, now).await?;
        let leaves_tree = new.used_by_tree < old.used_by_tree;
        if leaves_tree || new.used < old.used {
            losing.push(BudgetLosingSpending {
                department: owner,
                allocator: if leaves_tree {
                    node.parent
                } else {
                    Some(owner)
                },
                lifts_block: spending_removed_lifts_block(&old, &new),
            });
        }
    }
    Ok(losing)
}

fn spending_removed_lifts_block(old: &BudgetSpending, new: &BudgetSpending) -> bool {
    let removed = (old.used_by_tree - new.used_by_tree).max(old.used - new.used);
    let kept = BudgetSpending {
        used: new.used + removed,
        used_by_tree: old.used_by_tree,
        ..*new
    };
    let own_share =
        old.left() <= Decimal::ZERO && kept.left() <= Decimal::ZERO && new.left() > Decimal::ZERO;
    let whole_tree = old.used_by_tree >= old.allocated && new.used_by_tree < new.allocated;
    new.allocated > Decimal::ZERO && removed > Decimal::ZERO && (own_share || whole_tree)
}

fn spending_members_after_allocation(
    nodes: &mut HashMap<Uuid, BudgetNode>,
    parent: Uuid,
    child: Uuid,
    allocated: Decimal,
) -> HashSet<Uuid> {
    if let Some(node) = nodes.get_mut(&child) {
        node.parent = Some(parent);
        node.allocated = allocated;
    }
    budget_spending_members(nodes, parent)
}

async fn sum_spending_cost<C: ConnectionTrait>(
    db: &C,
    members: HashSet<Uuid>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Decimal, sea_orm::DbErr> {
    // Spend is the append-only usage_logs ledger, so deleting or editing chats cannot lower it. Each
    // row keeps the department it was spent in, so moving people cannot either.
    let sum: Option<Decimal> = usage_logs::Entity::find()
        .filter(usage_logs::Column::Department.is_in(members.iter().map(Uuid::to_string)))
        .filter(usage_logs::Column::Timestamp.gte(start))
        .filter(usage_logs::Column::Timestamp.lt(end))
        .select_only()
        .column_as(Expr::col(usage_logs::Column::CostUsd).sum(), "sum_cost")
        .into_tuple::<Option<Decimal>>()
        .one(db)
        .await?
        .flatten();

    Ok(sum.unwrap_or(Decimal::ZERO))
}

pub async fn sum_department_cost_total(
    db: &DatabaseConnection,
    dept_id: Uuid,
) -> Result<Decimal, sea_orm::DbErr> {
    let sum: Option<Decimal> = usage_logs::Entity::find()
        .filter(usage_logs::Column::Department.eq(dept_id.to_string()))
        .select_only()
        .column_as(Expr::col(usage_logs::Column::CostUsd).sum(), "sum_cost")
        .into_tuple::<Option<Decimal>>()
        .one(db)
        .await?
        .flatten();

    Ok(sum.unwrap_or(Decimal::ZERO))
}

pub struct DepartmentFunds {
    pub distributed: Decimal,
    pub used: Decimal,
    pub available: Decimal,
}

pub async fn department_funds(
    db: &DatabaseConnection,
    dept_id: Uuid,
) -> Result<DepartmentFunds, sea_orm::DbErr> {
    funds_of(db, &load_budget_nodes(db).await?, dept_id, Utc::now()).await
}

#[derive(Debug, Clone, Copy)]
struct BudgetSpending {
    allocated: Decimal,
    distributed: Decimal,
    used: Decimal,
    used_by_tree: Decimal,
    // What funded children spent beyond their own shares, added up child by child.
    overspent: Decimal,
}

impl BudgetSpending {
    fn left(&self) -> Decimal {
        budget_left(
            self.allocated,
            self.distributed,
            self.used,
            self.used_by_tree,
            self.overspent,
        )
    }
}

async fn spending_of<C: ConnectionTrait>(
    db: &C,
    nodes: &HashMap<Uuid, BudgetNode>,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<BudgetSpending, sea_orm::DbErr> {
    let node = nodes
        .get(&id)
        .ok_or_else(|| sea_orm::DbErr::Custom("department budget not found".into()))?;
    let (start, end) = period_bounds(&node.period, now);
    let funded_children: Vec<(Uuid, Decimal)> = nodes
        .iter()
        .filter(|(_, child)| child.parent == Some(id) && child.allocated > Decimal::ZERO)
        .map(|(&child, node)| (child, node.allocated))
        .collect();
    let everyone = descend(nodes, id, |_| true);
    let spend = spend_by_department(db, &everyone, start, end).await?;
    let total = |departments: &HashSet<Uuid>| -> Decimal {
        departments
            .iter()
            .filter_map(|department| spend.get(department))
            .copied()
            .sum()
    };
    let overspent = funded_children
        .iter()
        .map(|&(child, allocated)| {
            (total(&descend(nodes, child, |_| true)) - allocated).max(Decimal::ZERO)
        })
        .sum();
    Ok(BudgetSpending {
        allocated: node.allocated,
        distributed: funded_children
            .iter()
            .map(|(_, allocated)| *allocated)
            .sum(),
        used: total(&budget_spending_members(nodes, id)),
        used_by_tree: total(&everyone),
        overspent,
    })
}

async fn spend_by_department<C: ConnectionTrait>(
    db: &C,
    departments: &HashSet<Uuid>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<HashMap<Uuid, Decimal>, sea_orm::DbErr> {
    let rows: Vec<(Option<String>, Option<Decimal>)> = usage_logs::Entity::find()
        .filter(usage_logs::Column::Department.is_in(departments.iter().map(Uuid::to_string)))
        .filter(usage_logs::Column::Timestamp.gte(start))
        .filter(usage_logs::Column::Timestamp.lt(end))
        .select_only()
        .column(usage_logs::Column::Department)
        .column_as(Expr::col(usage_logs::Column::CostUsd).sum(), "sum_cost")
        .group_by(usage_logs::Column::Department)
        .into_tuple()
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(department, cost)| {
            Some((department?.parse().ok()?, cost.unwrap_or(Decimal::ZERO)))
        })
        .collect())
}

async fn funds_of<C: ConnectionTrait>(
    db: &C,
    nodes: &HashMap<Uuid, BudgetNode>,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<DepartmentFunds, sea_orm::DbErr> {
    let spending = spending_of(db, nodes, id, now).await?;
    Ok(DepartmentFunds {
        distributed: spending.distributed,
        used: spending.used,
        available: spending.left(),
    })
}

// What each child spends beyond its reserved share comes out of this department's own share;
// another child's unspent share doesn't cover it. The whole tree never spends past the allocation.
fn budget_left(
    allocated: Decimal,
    distributed: Decimal,
    used: Decimal,
    used_by_tree: Decimal,
    overspent: Decimal,
) -> Decimal {
    (allocated - distributed - used - overspent)
        .min(allocated - used_by_tree)
        .max(Decimal::ZERO)
}

async fn store_available(
    db: &DatabaseConnection,
    id: Uuid,
    available: Decimal,
) -> Result<(), sea_orm::DbErr> {
    departments::Entity::update_many()
        .col_expr(
            departments::Column::BudgetAvailable,
            Expr::val(available).into(),
        )
        .filter(departments::Column::Id.eq(id))
        .exec(db)
        .await
        .map(|_| ())
}

// Spending in a department can also use up the budgets above it, so those are refreshed as well.
pub async fn refresh_department_budget_available(
    db: &DatabaseConnection,
    dept_id: Uuid,
) -> Result<(), sea_orm::DbErr> {
    let nodes = load_budget_nodes(db).await?;
    let now = Utc::now();
    for owner in budget_owners(&nodes, dept_id)? {
        let funds = funds_of(db, &nodes, owner, now).await?;
        store_available(db, owner, funds.available).await?;
    }
    Ok(())
}

// Budget alerts read the cached value. A budget, move or delete anywhere can change what the
// departments above have left, and a move changes which departments are above, so all are redone.
pub async fn refresh_all_budget_available(db: &DatabaseConnection) -> Result<(), sea_orm::DbErr> {
    let nodes = load_budget_nodes(db).await?;
    let now = Utc::now();
    for (&id, node) in &nodes {
        let available = if node.allocated > Decimal::ZERO {
            funds_of(db, &nodes, id, now).await?.available
        } else {
            Decimal::ZERO
        };
        store_available(db, id, available).await?;
    }
    Ok(())
}

pub struct DepartmentBudgetStatus {
    pub owner: Uuid,
    pub period: BudgetPeriod,
    pub allocated: Decimal,
    pub distributed: Decimal,
    pub available: Decimal,
    pub action_on_exceed: ActionOnExceed,
    // The nearest department above whose used-up budget pauses this one.
    pub blocked_by: Option<Uuid>,
}

// `pending` is spend that is certain but not recorded yet, such as a reply still being written.
// A department above only blocks once its whole tree has spent its budget: until then a funded
// child may use its reserved share even when the parent has nothing left for itself.
pub async fn get_department_budget_status(
    db: &DatabaseConnection,
    dept_id: Uuid,
    pending: Decimal,
) -> Result<DepartmentBudgetStatus, sea_orm::DbErr> {
    let mut status = budget_status(db, dept_id, pending).await?;
    store_available(db, status.owner, status.available).await?;
    status.available = (status.available - pending).max(Decimal::ZERO);
    Ok(status)
}

// The same answer without storing it, for reads that happen far more often than spending.
pub async fn read_department_budget_status<C: ConnectionTrait>(
    db: &C,
    dept_id: Uuid,
) -> Result<DepartmentBudgetStatus, sea_orm::DbErr> {
    budget_status(db, dept_id, Decimal::ZERO).await
}

async fn budget_status<C: ConnectionTrait>(
    db: &C,
    dept_id: Uuid,
    pending: Decimal,
) -> Result<DepartmentBudgetStatus, sea_orm::DbErr> {
    let nodes = load_budget_nodes(db).await?;
    let now = Utc::now();
    let owners = budget_owners(&nodes, dept_id)?;
    let (owner, above) = owners
        .split_first()
        .ok_or_else(|| sea_orm::DbErr::Custom("department budget not found".into()))?;
    let funds = funds_of(db, &nodes, *owner, now).await?;

    let mut blocked_by = None;
    for id in above {
        let node = &nodes[id];
        if node.action_on_exceed != ActionOnExceed::Block {
            continue;
        }
        let (start, end) = period_bounds(&node.period, now);
        let used = sum_spending_cost(db, descend(&nodes, *id, |_| true), start, end).await?;
        if used + pending >= node.allocated {
            blocked_by = Some(*id);
            break;
        }
    }
    let node = &nodes[owner];
    Ok(DepartmentBudgetStatus {
        owner: *owner,
        period: node.period,
        allocated: node.allocated,
        distributed: funds.distributed,
        available: funds.available,
        action_on_exceed: node.action_on_exceed,
        blocked_by,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        BudgetHealth, BudgetNode, BudgetSpending, budget_left, budget_owners,
        budget_spending_members, requested_budget_allocation, spending_removed_lifts_block,
    };
    use crate::{
        auth::error::AuthError,
        models::departments::{ActionOnExceed, BudgetPeriod},
        services::{
            chat_stream_helpers::{DepartmentBudgetGate, department_budget_status},
            test_database::FreshDatabase,
        },
    };
    use rust_decimal::Decimal;
    use std::collections::{HashMap, HashSet};
    use uuid::Uuid;

    fn node(parent: Option<Uuid>, allocated: Decimal) -> BudgetNode {
        BudgetNode {
            parent,
            allocated,
            period: BudgetPeriod::Monthly,
            action_on_exceed: ActionOnExceed::Block,
        }
    }

    // What one funded child spent past its share, for cases with a single funded child.
    fn one_child_overspent(distributed: i64, used: i64, used_by_tree: i64) -> Decimal {
        Decimal::from((used_by_tree - used - distributed).max(0))
    }

    // Each case is (distributed, used, used by the whole tree) of a budget of 100.
    #[test]
    fn a_move_is_refused_only_when_removed_spending_lifts_a_block() {
        let lifts = |old: (i64, i64, i64), new: (i64, i64, i64)| {
            let spending = |(distributed, used, used_by_tree): (i64, i64, i64)| BudgetSpending {
                allocated: Decimal::from(100),
                distributed: distributed.into(),
                used: used.into(),
                used_by_tree: used_by_tree.into(),
                overspent: one_child_overspent(distributed, used, used_by_tree),
            };
            spending_removed_lifts_block(&spending(old), &spending(new))
        };
        assert!(lifts((0, 100, 100), (0, 70, 70)));
        assert!(lifts((20, 80, 100), (0, 80, 80)), "a funded child spent 20");
        assert!(
            lifts((40, 60, 60), (40, 40, 40)),
            "only the own share was used up"
        );
        assert!(
            lifts((40, 80, 100), (40, 60, 80)),
            "the other children are unblocked"
        );
        assert!(!lifts((0, 90, 90), (0, 60, 60)), "it wasn't used up");
        assert!(!lifts((0, 150, 150), (0, 120, 120)), "it stays used up");
        assert!(
            !lifts((20, 80, 80), (0, 80, 80)),
            "an unspent share goes back to the budget"
        );
        assert!(
            lifts((40, 60, 60), (40, 30, 60)),
            "a funded team's reserve now pays for it"
        );
        assert!(
            !lifts((40, 60, 60), (40, 60, 60)),
            "it still spends the shared part"
        );
    }

    #[test]
    fn a_child_spending_past_its_share_leaves_less_for_the_parent() {
        let left = |distributed: i64, used: i64, used_by_tree: i64| {
            budget_left(
                Decimal::from(100),
                Decimal::from(distributed),
                Decimal::from(used),
                Decimal::from(used_by_tree),
                one_child_overspent(distributed, used, used_by_tree),
            )
        };
        assert_eq!(left(20, 30, 40), Decimal::from(50));
        assert_eq!(left(20, 30, 50), Decimal::from(50));
        assert_eq!(left(20, 30, 65), Decimal::from(35));
        assert_eq!(left(20, 0, 100), Decimal::ZERO);
        assert_eq!(left(20, 0, 140), Decimal::ZERO);
    }

    #[test]
    fn one_childs_unspent_share_does_not_cover_another_childs_overspend() {
        // 100 split 40 and 40: one child spent nothing, the other 80, twice its share.
        let left = budget_left(
            Decimal::from(100),
            Decimal::from(80),
            Decimal::ZERO,
            Decimal::from(80),
            Decimal::from(40),
        );
        assert_eq!(left, Decimal::ZERO);
        let within = budget_left(
            Decimal::from(100),
            Decimal::from(80),
            Decimal::ZERO,
            Decimal::from(30),
            Decimal::ZERO,
        );
        assert_eq!(within, Decimal::from(20));
    }

    #[test]
    fn unfunded_children_inherit_the_nearest_funded_ancestor() {
        let root = Uuid::new_v4();
        let child = Uuid::new_v4();
        let grandchild = Uuid::new_v4();
        let funded = Uuid::new_v4();
        let nodes = HashMap::from([
            (root, node(None, Decimal::from(100))),
            (child, node(Some(root), Decimal::ZERO)),
            (grandchild, node(Some(child), Decimal::ZERO)),
            (funded, node(Some(root), Decimal::from(20))),
        ]);
        assert_eq!(budget_owners(&nodes, grandchild).unwrap(), vec![root]);
        assert_eq!(budget_owners(&nodes, funded).unwrap(), vec![funded, root]);
        assert_eq!(
            budget_spending_members(&nodes, root),
            HashSet::from([root, child, grandchild])
        );
    }

    #[test]
    fn entirely_unbudgeted_trees_remain_unlimited_and_cycles_fail_closed() {
        let root = Uuid::new_v4();
        let child = Uuid::new_v4();
        let mut nodes = HashMap::from([
            (root, node(None, Decimal::ZERO)),
            (child, node(Some(root), Decimal::ZERO)),
        ]);
        assert_eq!(budget_owners(&nodes, child).unwrap(), vec![root]);
        nodes.get_mut(&root).unwrap().parent = Some(child);
        assert!(budget_owners(&nodes, child).is_err());
        assert!(budget_owners(&nodes, Uuid::new_v4()).is_err());
    }

    #[test]
    fn funding_a_child_moves_its_existing_usage_out_of_the_parents_spend() {
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        let mut nodes = HashMap::from([
            (parent, node(None, Decimal::from(100))),
            (child, node(Some(parent), Decimal::ZERO)),
        ]);
        assert_eq!(budget_spending_members(&nodes, parent).len(), 2);
        assert_eq!(
            super::spending_members_after_allocation(&mut nodes, parent, child, Decimal::from(80)),
            HashSet::from([parent])
        );
        assert_eq!(
            super::spending_members_after_allocation(&mut nodes, parent, child, Decimal::ZERO)
                .len(),
            2
        );
    }

    #[test]
    fn negative_budget_allocations_are_rejected() {
        assert!(matches!(
            requested_budget_allocation(-100.0),
            Err(AuthError::InvalidRequest {
                field: "budget_allocated"
            })
        ));
        assert!(requested_budget_allocation(-0.01).is_err());
    }

    #[test]
    fn zero_and_positive_budget_allocations_are_kept() {
        assert_eq!(requested_budget_allocation(0.0).ok(), Some(Decimal::ZERO));
        assert_eq!(
            requested_budget_allocation(12.5).ok(),
            Some(Decimal::new(125, 1))
        );
    }

    fn health(allocated: i64, available: i64) -> BudgetHealth {
        delegating_health(allocated, 0, available)
    }

    fn delegating_health(allocated: i64, distributed: i64, available: i64) -> BudgetHealth {
        BudgetHealth::classify(
            Decimal::from(allocated),
            Decimal::from(distributed),
            Decimal::from(available),
        )
    }

    #[test]
    fn department_without_budget_is_unlimited_not_exhausted() {
        assert_eq!(health(0, 0), BudgetHealth::Unlimited);
    }

    #[test]
    fn department_without_budget_stays_unlimited_whatever_available_holds() {
        assert_eq!(health(0, 50), BudgetHealth::Unlimited);
        assert_eq!(health(-10, 0), BudgetHealth::Unlimited);
    }

    #[test]
    fn spent_budget_is_exhausted() {
        assert_eq!(health(100, 0), BudgetHealth::Exhausted);
        assert_eq!(health(100, -5), BudgetHealth::Exhausted);
    }

    #[test]
    fn budget_at_or_below_twenty_percent_is_low() {
        assert_eq!(health(100, 20), BudgetHealth::Low);
        assert_eq!(health(100, 1), BudgetHealth::Low);
    }

    #[test]
    fn low_is_measured_against_the_share_kept_after_funding_children() {
        assert_eq!(delegating_health(100, 80, 20), BudgetHealth::Healthy);
        assert_eq!(delegating_health(100, 60, 9), BudgetHealth::Healthy);
        assert_eq!(delegating_health(100, 60, 8), BudgetHealth::Low);
        assert_eq!(delegating_health(100, 100, 0), BudgetHealth::Exhausted);
    }

    #[test]
    fn budget_above_twenty_percent_is_healthy() {
        assert_eq!(health(100, 21), BudgetHealth::Healthy);
        assert_eq!(health(100, 100), BudgetHealth::Healthy);
    }

    struct Workspace {
        fresh: FreshDatabase,
        admin: Uuid,
        spender: Uuid,
        sales: Uuid,
        child: Uuid,
    }

    impl Workspace {
        // Sales has 100 a month and blocks; its child department has 20 a day and only warns.
        async fn create() -> Self {
            let w = Self {
                fresh: FreshDatabase::create().await,
                admin: Uuid::new_v4(),
                spender: Uuid::new_v4(),
                sales: Uuid::new_v4(),
                child: Uuid::new_v4(),
            };
            let (sales, child) = (w.sales, w.child);
            let mut sql = format!(
                r#"INSERT INTO departments (id, name, description, "parentId", path, depth, "budgetAllocated", "budgetPeriod", "actionOnExceed", "createdAt", "updatedAt")
                     VALUES ('{sales}', 'Sales', '', NULL, 'sales', 0, 100, 'monthly', 'block', now(), now()),
                            ('{child}', 'Child', '', '{sales}', 'sales.child', 1, 20, 'daily', 'warn', now(), now());"#
            );
            for (id, name, role) in [
                (w.admin, "admin", "Super Admin"),
                (w.spender, "spender", "User"),
            ] {
                sql.push_str(&format!(
                    r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                         VALUES ('{id}', 'active', '{name}@example.invalid', true, false, now(), now(), now());
                       INSERT INTO user_role_assignments (id, "userId", "roleId", "assignedBy", "createdAt", "updatedAt")
                         SELECT gen_random_uuid(), '{id}', id, '{id}', now(), now() FROM roles WHERE name = '{role}';"#
                ));
            }
            w.run(&sql).await;
            w.move_spender(sales).await;
            w
        }

        async fn run(&self, sql: &str) {
            use sea_orm::ConnectionTrait;
            self.fresh.db.execute_unprepared(sql).await.expect(sql);
        }

        async fn move_spender(&self, department: Uuid) {
            self.run(&format!(
                r#"UPDATE users SET "departmentId" = '{department}' WHERE id = '{}'"#,
                self.spender
            ))
            .await;
        }

        async fn spend(&self, usd: i64) {
            self.run(&format!(
                r#"INSERT INTO usage_logs (id, identifier, "userId", "modelProvider", "modelName", "requestTokens", "responseTokens", "totalTokens", "costUsd", "latencyMs", "timestamp", status)
                     VALUES (gen_random_uuid(), 'x', '{}', 'p', 'm', 0, 0, 0, {usd}, 0, now(), 'charged')"#,
                self.spender
            ))
            .await;
        }

        async fn gate(&self, department: Uuid, pending: i64) -> DepartmentBudgetGate {
            department_budget_status(&self.fresh.db, department, Decimal::from(pending))
                .await
                .expect("budget status")
                .0
        }

        async fn available(&self, department: Uuid) -> Decimal {
            super::refresh_department_budget_available(&self.fresh.db, self.child)
                .await
                .expect("refresh");
            use sea_orm::{EntityTrait, QuerySelect};
            crate::models::departments::Entity::find_by_id(department)
                .select_only()
                .column(crate::models::departments::Column::BudgetAvailable)
                .into_tuple()
                .one(&self.fresh.db)
                .await
                .unwrap()
                .unwrap()
        }
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn moving_the_person_who_spent_a_budget_does_not_reopen_it() {
        let w = Workspace::create().await;
        w.spend(80).await;
        assert_eq!(w.gate(w.sales, 0).await, DepartmentBudgetGate::Block);
        assert_eq!(
            w.gate(w.child, 0).await,
            DepartmentBudgetGate::Open,
            "a child keeps its reserved share when the parent used up its own"
        );
        w.spend(20).await;
        w.move_spender(w.child).await;
        assert_eq!(w.gate(w.sales, 0).await, DepartmentBudgetGate::Block);
        assert_eq!(w.gate(w.child, 0).await, DepartmentBudgetGate::Block);
        assert_eq!(w.available(w.sales).await, Decimal::ZERO);
        w.fresh.remove().await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_child_that_only_warns_still_stops_at_the_parents_limit() {
        let w = Workspace::create().await;
        w.move_spender(w.child).await;
        w.spend(60).await;
        assert_eq!(w.gate(w.child, 0).await, DepartmentBudgetGate::Warn);
        assert_eq!(w.gate(w.child, 39).await, DepartmentBudgetGate::Warn);
        assert_eq!(w.gate(w.child, 40).await, DepartmentBudgetGate::Block);
        assert_eq!(w.available(w.sales).await, Decimal::from(40));
        w.spend(40).await;
        assert_eq!(w.gate(w.child, 0).await, DepartmentBudgetGate::Block);
        assert_eq!(w.gate(w.sales, 0).await, DepartmentBudgetGate::Block);

        crate::services::department_helpers::delete_department_with_scoped_assignments(
            &w.fresh.db,
            w.child,
            w.admin,
        )
        .await
        .expect("delete the child");
        assert_eq!(
            w.gate(w.sales, 0).await,
            DepartmentBudgetGate::Block,
            "deleting the child does not give its spending back"
        );
        w.fresh.remove().await;
    }
}
