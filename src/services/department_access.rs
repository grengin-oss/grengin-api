// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::fmt;

use rust_decimal::{Decimal, RoundingStrategy};
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait,
    QueryFilter, QuerySelect,
    sea_query::{Expr, Query},
};
use uuid::Uuid;

use crate::{
    auth::{
        error::AuthError,
        permissions::{
            PERMISSION_BUDGET_ALLOCATE, PERMISSION_DEPARTMENTS_MANAGE, PERMISSION_DEPARTMENTS_VIEW,
            PERMISSION_USERS_MANAGE, ROLE_USER,
        },
    },
    dto::admin_department::DepartmentChangeDeniedPayload,
    models::{
        departments::{self, ActionOnExceed, BudgetPeriod},
        roles, user_role_assignments, users,
    },
    services::{
        auth_audit::{build_audit_payload, record_auth_event},
        authorization::AuthorizationService,
        permission_grants::{
            DepartmentScope, PermissionGrants, load_active_holders, load_department_path,
            load_user_department_paths,
        },
    },
};

const BUDGET_STORAGE_SCALE: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepartmentChangeDenial {
    DepartmentOutsideScope,
    MemberOutsideScope,
    NewParentOutsideScope,
    BudgetAllocatorOutsideScope,
    OwnMembership,
    LeavesTopLevelTeam,
}

impl fmt::Display for DepartmentChangeDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::DepartmentOutsideScope => "department_outside_scope",
            Self::MemberOutsideScope => "member_outside_scope",
            Self::NewParentOutsideScope => "new_parent_outside_scope",
            Self::BudgetAllocatorOutsideScope => "budget_allocator_outside_scope",
            Self::OwnMembership => "own_membership",
            Self::LeavesTopLevelTeam => "leaves_top_level_team",
        };
        f.write_str(reason)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetSettings {
    pub allocated: Decimal,
    pub period: BudgetPeriod,
    pub action_on_exceed: ActionOnExceed,
}

pub fn check_member_move(
    grants: &PermissionGrants,
    target: DepartmentScope<'_>,
    sources: &[DepartmentScope<'_>],
) -> Result<(), DepartmentChangeDenial> {
    if !grants.holds(PERMISSION_DEPARTMENTS_MANAGE, target) {
        return Err(DepartmentChangeDenial::DepartmentOutsideScope);
    }
    // An unassigned user belongs to no other department, so taking one in removes nobody from a team.
    if sources.iter().any(|source| {
        *source != DepartmentScope::OrgWide && !grants.holds(PERMISSION_DEPARTMENTS_MANAGE, *source)
    }) {
        return Err(DepartmentChangeDenial::MemberOutsideScope);
    }
    Ok(())
}

pub fn check_reparent(
    grants: &PermissionGrants,
    department: DepartmentScope<'_>,
    new_parent: DepartmentScope<'_>,
) -> Result<(), DepartmentChangeDenial> {
    if !grants.holds(PERMISSION_DEPARTMENTS_MANAGE, department) {
        return Err(DepartmentChangeDenial::DepartmentOutsideScope);
    }
    if !grants.holds(PERMISSION_DEPARTMENTS_MANAGE, new_parent) {
        return Err(DepartmentChangeDenial::NewParentOutsideScope);
    }
    Ok(())
}

pub fn check_budget_change(
    grants: &PermissionGrants,
    allocator: DepartmentScope<'_>,
) -> Result<(), DepartmentChangeDenial> {
    if grants.holds(PERMISSION_BUDGET_ALLOCATE, allocator) {
        Ok(())
    } else {
        Err(DepartmentChangeDenial::BudgetAllocatorOutsideScope)
    }
}

// Saving a budget answers with the department it belongs to, so it takes the right to see that
// department as well.
pub fn check_budget_save(
    grants: &PermissionGrants,
    department: DepartmentScope<'_>,
    allocator: DepartmentScope<'_>,
) -> Result<(), DepartmentChangeDenial> {
    if !grants.holds(PERMISSION_DEPARTMENTS_VIEW, department) {
        return Err(DepartmentChangeDenial::DepartmentOutsideScope);
    }
    check_budget_change(grants, allocator)
}

pub fn budget_change_requires_allocate(
    current: &BudgetSettings,
    updated: &BudgetSettings,
    parent_changed: bool,
) -> bool {
    let stored_allocation = updated
        .allocated
        .round_dp_with_strategy(BUDGET_STORAGE_SCALE, RoundingStrategy::MidpointAwayFromZero);
    stored_allocation != current.allocated
        || updated.period != current.period
        || updated.action_on_exceed != current.action_on_exceed
        || (parent_changed && stored_allocation > Decimal::ZERO)
}

// Who a department admin may take in: unassigned people with no role beyond User, so never an
// unassigned Super Admin or IT Admin, even if that role has no permissions. The user list offers
// exactly these people and the move accepts no others.
pub fn can_be_taken_in() -> Condition {
    let other_role_holders = Query::select()
        .column((
            user_role_assignments::Entity,
            user_role_assignments::Column::UserId,
        ))
        .from(user_role_assignments::Entity)
        .inner_join(
            roles::Entity,
            Expr::col((roles::Entity, roles::Column::Id)).equals((
                user_role_assignments::Entity,
                user_role_assignments::Column::RoleId,
            )),
        )
        .and_where(Expr::col((roles::Entity, roles::Column::Name)).ne(ROLE_USER))
        .to_owned();
    Condition::all()
        .add(users::Column::DepartmentId.is_null())
        .add(users::Column::Id.not_in_subquery(other_role_holders))
}

async fn all_can_be_taken_in<C: ConnectionTrait>(
    conn: &C,
    unassigned: Vec<Uuid>,
) -> Result<bool, AuthError> {
    let expected = unassigned.len() as u64;
    let eligible = users::Entity::find()
        .filter(users::Column::Id.is_in(unassigned))
        .filter(can_be_taken_in())
        .count(conn)
        .await
        .map_err(|e| {
            eprintln!("unassigned users lookup error: {e}");
            AuthError::DbTimeout
        })?;
    Ok(eligible == expected)
}

pub async fn member_move_denial<C: ConnectionTrait>(
    conn: &C,
    actor_id: Uuid,
    target_department_id: Uuid,
    user_ids: &[Uuid],
) -> Result<Option<DepartmentChangeDenial>, AuthError> {
    let grants = PermissionGrants::load(conn, actor_id).await?;
    let target_path = load_department_path(conn, Some(target_department_id)).await?;
    let user_paths = load_user_department_paths(conn, user_ids).await?;
    let sources: Vec<DepartmentScope<'_>> = user_paths
        .values()
        .map(|path| DepartmentScope::from_path(path.as_deref()))
        .collect();
    if let Err(denial) = check_member_move(
        &grants,
        DepartmentScope::from_path(target_path.as_deref()),
        &sources,
    ) {
        return Ok(Some(denial));
    }
    if grants.holds(PERMISSION_DEPARTMENTS_MANAGE, DepartmentScope::OrgWide) {
        return Ok(None);
    }
    let unassigned = user_paths
        .iter()
        .filter(|(_, path)| path.is_none())
        .map(|(id, _)| *id)
        .collect();
    let allowed = all_can_be_taken_in(conn, unassigned).await?;
    Ok((!allowed).then_some(DepartmentChangeDenial::MemberOutsideScope))
}

// Moving a member changes the policies that bind them, so it needs the same authority as editing them.
pub async fn ensure_members_manageable<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    user_ids: &[Uuid],
) -> Result<(), AuthError> {
    for &user_id in user_ids {
        crate::services::role_assignment::ensure_user_management_allowed(db, actor_id, user_id)
            .await?;
    }
    Ok(())
}

// Says whether removed members join the team above. A department admin may take people out of its
// team, except themselves: they join the team above, whose budget then applies to them. Nothing is
// above a top-level team, so leaving one means no team budget or model limits, which only someone
// who manages users across the organization may allow.
pub async fn removed_members_join_parent(
    db: &DatabaseConnection,
    actor_id: Uuid,
    department_id: Uuid,
    user_ids: &[Uuid],
    asked_for_parent: bool,
) -> Result<bool, AuthError> {
    if AuthorizationService::new(db)
        .holds_org_wide(actor_id, PERMISSION_USERS_MANAGE)
        .await?
    {
        return Ok(asked_for_parent);
    }
    let denial = if user_ids.contains(&actor_id) {
        Some(DepartmentChangeDenial::OwnMembership)
    } else if department_parent(db, department_id).await?.is_none() {
        Some(DepartmentChangeDenial::LeavesTopLevelTeam)
    } else {
        None
    };
    match denial {
        None => Ok(true),
        Some(denial) => {
            Err(deny_department_change(db, actor_id, Some(department_id), denial).await)
        }
    }
}

pub async fn department_parent<C: ConnectionTrait>(
    db: &C,
    department_id: Uuid,
) -> Result<Option<Uuid>, AuthError> {
    departments::Entity::find_by_id(department_id)
        .select_only()
        .column(departments::Column::ParentId)
        .into_tuple::<Option<Uuid>>()
        .one(db)
        .await
        .map(Option::flatten)
        .map_err(|e| {
            eprintln!("department parent lookup error: {e}");
            AuthError::DbTimeout
        })
}

pub async fn ensure_member_release_to_parent_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    department_id: Uuid,
) -> Result<(), AuthError> {
    let parent_id = department_parent(db, department_id).await?;
    // Releasing members of a top-level department leaves them unassigned, outside every department
    // policy and budget, which only an org-wide user manager may do.
    let Some(parent_id) = parent_id else {
        return crate::services::role_assignment::ensure_user_unassignment_allowed(
            db, actor_id, None,
        )
        .await;
    };
    let grants = PermissionGrants::load(db, actor_id).await?;
    let parent_path = load_department_path(db, Some(parent_id)).await?;
    let department_path = load_department_path(db, Some(department_id)).await?;
    let result = check_member_move(
        &grants,
        DepartmentScope::from_path(parent_path.as_deref()),
        &[DepartmentScope::from_path(department_path.as_deref())],
    );
    finish(db, actor_id, Some(parent_id), result).await
}

pub async fn ensure_reparent_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    department_id: Uuid,
    new_parent_id: Option<Uuid>,
) -> Result<(), AuthError> {
    let grants = PermissionGrants::load(db, actor_id).await?;
    let department_path = load_department_path(db, Some(department_id)).await?;
    let parent_path = load_department_path(db, new_parent_id).await?;
    let result = check_reparent(
        &grants,
        DepartmentScope::from_path(department_path.as_deref()),
        DepartmentScope::from_path(parent_path.as_deref()),
    );
    finish(db, actor_id, Some(department_id), result).await
}

pub async fn ensure_budget_change_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    department_id: Uuid,
    allocator_department_id: Option<Uuid>,
) -> Result<(), AuthError> {
    let grants = PermissionGrants::load(db, actor_id).await?;
    let allocator_path = load_department_path(db, allocator_department_id).await?;
    let result = check_budget_change(
        &grants,
        DepartmentScope::from_path(allocator_path.as_deref()),
    );
    finish(db, actor_id, Some(department_id), result).await
}

pub async fn ensure_budget_save_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    department_id: Uuid,
    allocator_department_id: Option<Uuid>,
) -> Result<(), AuthError> {
    let grants = PermissionGrants::load(db, actor_id).await?;
    let department_path = load_department_path(db, Some(department_id)).await?;
    let allocator_path = load_department_path(db, allocator_department_id).await?;
    let result = check_budget_save(
        &grants,
        DepartmentScope::from_path(department_path.as_deref()),
        DepartmentScope::from_path(allocator_path.as_deref()),
    );
    finish(db, actor_id, Some(department_id), result).await
}

// Everyone the check above lets save this department's budget.
pub async fn budget_saver_ids<C: ConnectionTrait>(
    db: &C,
    department_id: Uuid,
    allocator_department_id: Option<Uuid>,
) -> Result<Vec<Uuid>, AuthError> {
    let department_path = load_department_path(db, Some(department_id)).await?;
    let allocator_path = load_department_path(db, allocator_department_id).await?;
    let department = DepartmentScope::from_path(department_path.as_deref());
    let allocator = DepartmentScope::from_path(allocator_path.as_deref());
    let holders = load_active_holders(
        db,
        &[PERMISSION_DEPARTMENTS_VIEW, PERMISSION_BUDGET_ALLOCATE],
    )
    .await?;
    Ok(holders
        .into_iter()
        .filter(|(_, grants)| check_budget_save(grants, department, allocator).is_ok())
        .map(|(user_id, _)| user_id)
        .collect())
}

async fn finish<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    department_id: Option<Uuid>,
    result: Result<(), DepartmentChangeDenial>,
) -> Result<(), AuthError> {
    match result {
        Ok(()) => Ok(()),
        Err(denial) => Err(deny_department_change(db, actor_id, department_id, denial).await),
    }
}

pub async fn deny_department_change<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    department_id: Option<Uuid>,
    denial: DepartmentChangeDenial,
) -> AuthError {
    if let Some(payload) = build_audit_payload(DepartmentChangeDeniedPayload {
        reason: denial.to_string(),
        department_id,
    }) {
        let _ = record_auth_event(db, "auth.permission_denied", Some(actor_id), payload).await;
    }
    AuthError::PermissionDenied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::permission_grants::tests::grant;

    fn department_admin(scope: &str) -> PermissionGrants {
        PermissionGrants::from_rows(
            &[],
            vec![
                grant("departments:view", true, Some(scope)),
                grant("departments:manage", true, Some(scope)),
                grant("budget:allocate", true, Some(scope)),
            ],
        )
    }

    fn org_wide_admin() -> PermissionGrants {
        PermissionGrants::from_rows(
            &[],
            vec![
                grant("departments:view", true, None),
                grant("departments:manage", true, None),
                grant("budget:allocate", true, None),
            ],
        )
    }

    fn settings(allocated: Decimal) -> BudgetSettings {
        BudgetSettings {
            allocated,
            period: BudgetPeriod::Monthly,
            action_on_exceed: ActionOnExceed::Block,
        }
    }

    #[test]
    fn scoped_admin_can_move_member_between_departments_in_scope() {
        let result = check_member_move(
            &department_admin("a.b"),
            DepartmentScope::Department("a.b.c"),
            &[
                DepartmentScope::Department("a.b"),
                DepartmentScope::Department("a.b.d"),
            ],
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn scoped_admin_cannot_pull_user_from_outside_scope() {
        let result = check_member_move(
            &department_admin("a.b"),
            DepartmentScope::Department("a.b"),
            &[
                DepartmentScope::Department("a.b.c"),
                DepartmentScope::Department("a.x"),
            ],
        );
        assert_eq!(result, Err(DepartmentChangeDenial::MemberOutsideScope));
    }

    #[test]
    fn scoped_admin_can_take_in_unassigned_user() {
        let result = check_member_move(
            &department_admin("a.b"),
            DepartmentScope::Department("a.b"),
            &[DepartmentScope::OrgWide],
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn unassigned_user_does_not_let_another_departments_member_through() {
        let result = check_member_move(
            &department_admin("a.b"),
            DepartmentScope::Department("a.b"),
            &[DepartmentScope::OrgWide, DepartmentScope::Department("a.x")],
        );
        assert_eq!(result, Err(DepartmentChangeDenial::MemberOutsideScope));
    }

    #[test]
    fn scoped_admin_cannot_put_unassigned_user_outside_scope() {
        let result = check_member_move(
            &department_admin("a.b"),
            DepartmentScope::Department("a.x"),
            &[DepartmentScope::OrgWide],
        );
        assert_eq!(result, Err(DepartmentChangeDenial::DepartmentOutsideScope));
    }

    #[test]
    fn scoped_admin_cannot_push_members_into_department_outside_scope() {
        let result = check_member_move(
            &department_admin("a.b"),
            DepartmentScope::Department("a"),
            &[DepartmentScope::Department("a.b")],
        );
        assert_eq!(result, Err(DepartmentChangeDenial::DepartmentOutsideScope));
    }

    #[test]
    fn org_wide_admin_can_move_any_user_including_unassigned() {
        let result = check_member_move(
            &org_wide_admin(),
            DepartmentScope::Department("z"),
            &[DepartmentScope::OrgWide, DepartmentScope::Department("a.b")],
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn scoped_admin_can_reparent_within_scope() {
        let result = check_reparent(
            &department_admin("a"),
            DepartmentScope::Department("a.b.c"),
            DepartmentScope::Department("a.d"),
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn scoped_admin_cannot_reparent_under_department_outside_scope() {
        let result = check_reparent(
            &department_admin("a.b"),
            DepartmentScope::Department("a.b.c"),
            DepartmentScope::Department("a.x"),
        );
        assert_eq!(result, Err(DepartmentChangeDenial::NewParentOutsideScope));
    }

    #[test]
    fn scoped_admin_cannot_move_department_to_top_level() {
        let result = check_reparent(
            &department_admin("a.b"),
            DepartmentScope::Department("a.b.c"),
            DepartmentScope::OrgWide,
        );
        assert_eq!(result, Err(DepartmentChangeDenial::NewParentOutsideScope));
    }

    #[test]
    fn scoped_admin_cannot_reparent_department_outside_scope() {
        let result = check_reparent(
            &department_admin("a.b"),
            DepartmentScope::Department("a.c"),
            DepartmentScope::Department("a.b"),
        );
        assert_eq!(result, Err(DepartmentChangeDenial::DepartmentOutsideScope));
    }

    #[test]
    fn org_wide_admin_can_reparent_anywhere() {
        let result = check_reparent(
            &org_wide_admin(),
            DepartmentScope::Department("a.b"),
            DepartmentScope::OrgWide,
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn scoped_admin_can_change_child_budget_but_not_own() {
        let admin = department_admin("a.b");
        assert_eq!(
            check_budget_change(&admin, DepartmentScope::Department("a.b")),
            Ok(())
        );
        assert_eq!(
            check_budget_change(&admin, DepartmentScope::Department("a")),
            Err(DepartmentChangeDenial::BudgetAllocatorOutsideScope)
        );
    }

    #[test]
    fn top_level_budget_change_needs_org_wide_allocate() {
        assert_eq!(
            check_budget_change(&department_admin("a"), DepartmentScope::OrgWide),
            Err(DepartmentChangeDenial::BudgetAllocatorOutsideScope)
        );
        assert_eq!(
            check_budget_change(&org_wide_admin(), DepartmentScope::OrgWide),
            Ok(())
        );
    }

    #[test]
    fn departments_manage_without_budget_allocate_cannot_change_budget() {
        let grants =
            PermissionGrants::from_rows(&[], vec![grant("departments:manage", true, None)]);
        assert_eq!(
            check_budget_change(&grants, DepartmentScope::Department("a")),
            Err(DepartmentChangeDenial::BudgetAllocatorOutsideScope)
        );
    }

    #[test]
    fn saving_a_budget_needs_the_right_to_set_it_and_to_see_the_department() {
        let team = DepartmentScope::Department("a.b");
        let above = DepartmentScope::Department("a");
        let holding = |permissions: &[&str]| {
            let rows = permissions
                .iter()
                .map(|key| grant(key, true, None))
                .collect();
            PermissionGrants::from_rows(&[], rows)
        };
        assert_eq!(
            check_budget_save(
                &holding(&["departments:view", "budget:allocate"]),
                team,
                above
            ),
            Ok(())
        );
        assert_eq!(
            check_budget_save(&department_admin("a"), team, above),
            Ok(())
        );
        assert_eq!(
            check_budget_save(
                &holding(&["departments:manage", "budget:allocate"]),
                team,
                above
            ),
            Err(DepartmentChangeDenial::DepartmentOutsideScope)
        );
        assert_eq!(
            check_budget_save(
                &holding(&["departments:view", "departments:manage"]),
                team,
                above
            ),
            Err(DepartmentChangeDenial::BudgetAllocatorOutsideScope)
        );
        assert_eq!(
            check_budget_save(&department_admin("a.b"), team, above),
            Err(DepartmentChangeDenial::BudgetAllocatorOutsideScope)
        );
    }

    #[test]
    fn unchanged_budget_fields_do_not_require_allocate() {
        let current = settings(Decimal::new(123456, 2));
        let resent = settings(Decimal::from_f32_retain(1234.56).unwrap_or_default());
        assert!(!budget_change_requires_allocate(&current, &resent, false));
    }

    #[test]
    fn budget_amount_period_or_mode_change_requires_allocate() {
        let current = settings(Decimal::new(10000, 2));
        assert!(budget_change_requires_allocate(
            &current,
            &settings(Decimal::new(20000, 2)),
            false
        ));

        let mut period = current;
        period.period = BudgetPeriod::Yearly;
        assert!(budget_change_requires_allocate(&current, &period, false));

        let mut mode = current;
        mode.action_on_exceed = ActionOnExceed::Warn;
        assert!(budget_change_requires_allocate(&current, &mode, false));
    }

    #[test]
    fn moving_funded_department_requires_allocate_at_new_parent() {
        let funded = settings(Decimal::new(500, 0));
        assert!(budget_change_requires_allocate(&funded, &funded, true));

        let unfunded = settings(Decimal::ZERO);
        assert!(!budget_change_requires_allocate(&unfunded, &unfunded, true));
    }

    #[test]
    fn department_change_denials_are_stable_audit_strings() {
        assert_eq!(
            DepartmentChangeDenial::MemberOutsideScope.to_string(),
            "member_outside_scope"
        );
        assert_eq!(
            DepartmentChangeDenial::BudgetAllocatorOutsideScope.to_string(),
            "budget_allocator_outside_scope"
        );
    }
}
