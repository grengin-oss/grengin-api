// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{HashMap, HashSet},
    fmt,
};

use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait, JoinType,
    PaginatorTrait, QueryFilter, QuerySelect, RelationTrait, sea_query::LockType,
};
use uuid::Uuid;

use crate::{
    auth::{
        error::AuthError,
        permissions::{
            HR_ASSIGNABLE_ROLES, MEMBER_FEATURES, PERMISSION_MCP_ADMIN, PERMISSION_ROLES_ASSIGN,
            PERMISSION_USERS_MANAGE, ROLE_HR_ADMIN, ROLE_SUPER_ADMIN, ROLE_USER, permission_key,
        },
    },
    dto::admin_roles::RoleChangeDeniedPayload,
    models::{
        mcp_access_policies::{self, McpAccessType},
        permissions, role_permissions, roles, user_role_assignments,
        users::{self, UserStatus},
    },
    services::{
        auth_audit::{build_audit_payload, record_auth_event},
        permission_grants::{
            DepartmentScope, PermissionGrants, load_department_path, load_user_department_paths,
        },
    },
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleChangeDenial {
    SuperAdminOnly,
    SuperAdminMustBeOrgWide,
    ScopeOutsideAssignerScope,
    UserOutsideAssignerScope,
    OwnRoles,
    RoleNotAssignable,
    ConnectorAdminOnly,
    SystemRoleFixed,
    SystemRoleNameFixed,
    MemberFeaturesOnly,
    MissingRolePermissions(Vec<String>),
}

impl fmt::Display for RoleChangeDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::SuperAdminOnly => "super_admin_only",
            Self::SuperAdminMustBeOrgWide => "super_admin_must_be_org_wide",
            Self::ScopeOutsideAssignerScope => "scope_outside_assigner_scope",
            Self::UserOutsideAssignerScope => "user_outside_assigner_scope",
            Self::OwnRoles => "own_roles",
            Self::RoleNotAssignable => "role_not_assignable",
            Self::ConnectorAdminOnly => "connector_admin_only",
            Self::SystemRoleFixed => "system_role_fixed",
            Self::SystemRoleNameFixed => "system_role_name_fixed",
            Self::MemberFeaturesOnly => "member_features_only",
            Self::MissingRolePermissions(_) => "missing_role_permissions",
        };
        f.write_str(reason)
    }
}

pub struct RoleAssignmentRequest<'a> {
    pub role_name: &'a str,
    pub role_permissions: &'a [String],
    pub scope: DepartmentScope<'a>,
    pub user_department: DepartmentScope<'a>,
}

pub fn check_role_assignment(
    assigner: &PermissionGrants,
    request: &RoleAssignmentRequest<'_>,
) -> Result<(), RoleChangeDenial> {
    if request.role_name == ROLE_SUPER_ADMIN && !assigner.is_super_admin() {
        return Err(RoleChangeDenial::SuperAdminOnly);
    }
    if !assigner.holds(PERMISSION_ROLES_ASSIGN, request.scope) {
        return Err(RoleChangeDenial::ScopeOutsideAssignerScope);
    }
    if !assigner.holds(PERMISSION_ROLES_ASSIGN, request.user_department) {
        return Err(RoleChangeDenial::UserOutsideAssignerScope);
    }
    if assigns_from_hr_list(assigner) {
        return if HR_ASSIGNABLE_ROLES.contains(&request.role_name) {
            Ok(())
        } else {
            Err(RoleChangeDenial::RoleNotAssignable)
        };
    }
    check_permissions_held(assigner, request.role_permissions, request.scope)
}

fn assigns_from_hr_list(actor: &PermissionGrants) -> bool {
    !actor.is_super_admin()
        && actor.has_org_wide_role(ROLE_HR_ADMIN)
        && actor.holds(PERMISSION_ROLES_ASSIGN, DepartmentScope::OrgWide)
}

// Role-name checks treat Super Admin as global, so a department-scoped Super Admin
// grant would act org-wide in some places and scoped in others.
pub fn check_super_admin_grant_scope(
    role_name: &str,
    scope_department_id: Option<Uuid>,
) -> Result<(), RoleChangeDenial> {
    if role_name == ROLE_SUPER_ADMIN && scope_department_id.is_some() {
        Err(RoleChangeDenial::SuperAdminMustBeOrgWide)
    } else {
        Ok(())
    }
}

// Admin roles mean the same thing in every workspace, so people copy one to change it. User is
// what everyone gets, so its member features can be switched, but never into an admin role.
// Sign-up and migrations find it by name.
pub fn check_role_update(
    role: &roles::Model,
    new_name: Option<&str>,
    changed_permissions: &[String],
) -> Result<(), RoleChangeDenial> {
    if !role.is_system {
        Ok(())
    } else if role.name != ROLE_USER {
        Err(RoleChangeDenial::SystemRoleFixed)
    } else if new_name.is_some_and(|name| name != role.name) {
        Err(RoleChangeDenial::SystemRoleNameFixed)
    } else if changed_permissions
        .iter()
        .any(|key| !MEMBER_FEATURES.contains(&key.as_str()))
    {
        Err(RoleChangeDenial::MemberFeaturesOnly)
    } else {
        Ok(())
    }
}

// Covers removals as well as additions: taking a permission from a role takes it from everyone
// who holds the role, so it needs the same authority as granting it.
pub fn check_role_definition(
    editor: &PermissionGrants,
    changed_permissions: &[String],
) -> Result<(), RoleChangeDenial> {
    check_permissions_held(editor, changed_permissions, DepartmentScope::OrgWide)
}

// Changing a user's profile, status or account reaches every right that user holds, so the
// actor must hold each of the target's permissions at the scope it was granted, and only an
// org-wide Super Admin manages a Super Admin. Otherwise a scoped admin could disable an org-wide
// admin, or change its email and take the account over at the next sign-in.
pub fn check_user_management(
    actor: &PermissionGrants,
    target: &PermissionGrants,
) -> Result<(), RoleChangeDenial> {
    if actor.is_super_admin() {
        return Ok(());
    }
    if target.is_super_admin() {
        return Err(RoleChangeDenial::SuperAdminOnly);
    }
    // Otherwise HR could make someone an Observer and then no longer edit or remove them.
    if assigns_from_hr_list(actor) && target.has_only_roles(HR_ASSIGNABLE_ROLES) {
        return Ok(());
    }
    let mut missing: Vec<String> = target
        .effective()
        .filter(|(permission, scope)| !actor.holds(permission, *scope))
        .map(|(permission, _)| permission.to_string())
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(RoleChangeDenial::MissingRolePermissions(missing))
    }
}

pub fn check_user_unassignment(actor: &PermissionGrants) -> Result<(), RoleChangeDenial> {
    if actor.is_super_admin() || actor.holds(PERMISSION_USERS_MANAGE, DepartmentScope::OrgWide) {
        Ok(())
    } else {
        Err(RoleChangeDenial::UserOutsideAssignerScope)
    }
}

pub fn changed_permissions(existing: &[String], requested: &[String]) -> Vec<String> {
    let existing: HashSet<&String> = existing.iter().collect();
    let requested: HashSet<&String> = requested.iter().collect();
    let mut changed: Vec<String> = existing
        .symmetric_difference(&requested)
        .map(|permission| permission.to_string())
        .collect();
    changed.sort_unstable();
    changed
}

fn check_permissions_held(
    grants: &PermissionGrants,
    required: &[String],
    scope: DepartmentScope<'_>,
) -> Result<(), RoleChangeDenial> {
    if grants.is_super_admin() {
        return Ok(());
    }
    let missing = grants.missing(required, scope);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(RoleChangeDenial::MissingRolePermissions(missing))
    }
}

pub async fn load_role_permission_keys<C: ConnectionTrait>(
    db: &C,
    role_id: Uuid,
) -> Result<Vec<String>, AuthError> {
    let rows = role_permissions::Entity::find()
        .select_only()
        .column_as(permissions::Column::Domain, "domain")
        .column_as(permissions::Column::Action, "action")
        .join(
            JoinType::InnerJoin,
            role_permissions::Relation::Permissions.def(),
        )
        .filter(role_permissions::Column::RoleId.eq(role_id))
        .into_tuple::<(String, String)>()
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("role permissions lookup error: {e}");
            AuthError::DbTimeout
        })?;
    Ok(rows
        .into_iter()
        .map(|(domain, action)| permission_key(&domain, &action))
        .collect())
}

// Resolved before anything is written, so an unknown or repeated key cannot leave a role
// half-saved: a new role row without its permissions, or an existing role stripped of them.
pub async fn resolve_permission_ids<C: ConnectionTrait>(
    db: &C,
    keys: &[String],
) -> Result<Vec<(String, Uuid)>, AuthError> {
    let catalog: HashMap<String, Uuid> = permissions::Entity::find()
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("permissions lookup error: {e}");
            AuthError::DbTimeout
        })?
        .into_iter()
        .map(|permission| {
            (
                permission_key(&permission.domain, &permission.action),
                permission.id,
            )
        })
        .collect();
    match_permission_keys(&catalog, keys)
}

fn match_permission_keys(
    catalog: &HashMap<String, Uuid>,
    keys: &[String],
) -> Result<Vec<(String, Uuid)>, AuthError> {
    let mut seen = HashSet::new();
    keys.iter()
        .filter(|key| seen.insert(key.as_str()))
        .map(|key| {
            catalog
                .get(key)
                .map(|id| (key.clone(), *id))
                .ok_or(AuthError::ResourceNotFound)
        })
        .collect()
}

pub async fn ensure_role_assignment_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    role: &roles::Model,
    scope_department_id: Option<Uuid>,
    user_ids: &[Uuid],
) -> Result<(), AuthError> {
    if user_ids.is_empty() {
        return Ok(());
    }
    let scope_path = load_department_path(db, scope_department_id).await?;
    ensure_role_assignment_allowed_at(
        db,
        actor_id,
        role,
        scope_department_id,
        scope_path.as_deref(),
        user_ids,
    )
    .await
}

// For a scope that is not committed yet, such as a department being created, whose path is
// known but can't be read back by id.
pub async fn ensure_role_assignment_allowed_at<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    role: &roles::Model,
    scope_department_id: Option<Uuid>,
    scope_path: Option<&str>,
    user_ids: &[Uuid],
) -> Result<(), AuthError> {
    if user_ids.is_empty() {
        return Ok(());
    }
    let assigner = PermissionGrants::load(db, actor_id).await?;
    let role_permissions = load_role_permission_keys(db, role.id).await?;
    let user_paths = load_user_department_paths(db, user_ids).await?;

    for user_id in user_ids {
        let user_path = user_paths.get(user_id).ok_or(AuthError::ResourceNotFound)?;
        let request = RoleAssignmentRequest {
            role_name: &role.name,
            role_permissions: &role_permissions,
            scope: DepartmentScope::from_path(scope_path),
            user_department: DepartmentScope::from_path(user_path.as_deref()),
        };
        let checked = if *user_id == actor_id && !assigner.is_super_admin() {
            Err(RoleChangeDenial::OwnRoles)
        } else {
            check_role_assignment(&assigner, &request)
        };
        if let Err(denial) = checked {
            return Err(deny(
                db,
                actor_id,
                denial,
                Some(role.id),
                Some(*user_id),
                scope_department_id,
            )
            .await);
        }
    }
    Ok(())
}

pub async fn ensure_role_grant_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    role: &roles::Model,
    scope_department_id: Option<Uuid>,
    user_ids: &[Uuid],
) -> Result<(), AuthError> {
    if let Err(denial) = check_super_admin_grant_scope(&role.name, scope_department_id) {
        return Err(deny(
            db,
            actor_id,
            denial,
            Some(role.id),
            user_ids.first().copied(),
            scope_department_id,
        )
        .await);
    }
    ensure_role_assignment_allowed(db, actor_id, role, scope_department_id, user_ids).await
}

pub async fn deny_role_change(
    db: &DatabaseConnection,
    actor_id: Uuid,
    role_id: Uuid,
    denial: RoleChangeDenial,
) -> AuthError {
    deny(db, actor_id, denial, Some(role_id), None, None).await
}

pub async fn ensure_role_definition_allowed(
    db: &DatabaseConnection,
    actor_id: Uuid,
    role_id: Option<Uuid>,
    changed_permissions: &[String],
) -> Result<(), AuthError> {
    if changed_permissions.is_empty() {
        return Ok(());
    }
    let editor = PermissionGrants::load(db, actor_id).await?;
    match check_role_definition(&editor, changed_permissions) {
        Ok(()) => Ok(()),
        Err(denial) => Err(deny(db, actor_id, denial, role_id, None, None).await),
    }
}

pub async fn user_management_denial<C: ConnectionTrait>(
    conn: &C,
    actor_id: Uuid,
    target_user_id: Uuid,
) -> Result<Option<RoleChangeDenial>, AuthError> {
    let actor = PermissionGrants::load(conn, actor_id).await?;
    let target = PermissionGrants::load(conn, target_user_id).await?;
    Ok(check_user_management(&actor, &target).err())
}

pub async fn deny_user_management<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    target_user_id: Uuid,
    denial: RoleChangeDenial,
) -> AuthError {
    deny(db, actor_id, denial, None, Some(target_user_id), None).await
}

pub async fn ensure_user_management_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    target_user_id: Uuid,
) -> Result<(), AuthError> {
    match user_management_denial(db, actor_id, target_user_id).await? {
        None => Ok(()),
        Some(denial) => Err(deny_user_management(db, actor_id, target_user_id, denial).await),
    }
}

// A connector access rule can name a role, so whoever decides who holds that role across the
// organization decides who reaches the connector. A role held for one department only never
// matches such a rule. Older rules name the role by its name only.
async fn connector_rules_use_role<C: ConnectionTrait>(
    db: &C,
    role: &roles::Model,
) -> Result<bool, AuthError> {
    mcp_access_policies::Entity::find()
        .filter(mcp_access_policies::Column::AccessType.eq(McpAccessType::Role))
        .filter(
            Condition::any()
                .add(mcp_access_policies::Column::RoleId.eq(role.id))
                .add(
                    Condition::all()
                        .add(mcp_access_policies::Column::RoleId.is_null())
                        .add(mcp_access_policies::Column::RoleName.eq(role.name.as_str())),
                ),
        )
        .count(db)
        .await
        .map(|rules| rules > 0)
        .map_err(|e| {
            eprintln!("connector rules for role lookup error: {e}");
            AuthError::DbTimeout
        })
}

pub async fn ensure_role_holder_change_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    role: &roles::Model,
    scope_department_id: Option<Uuid>,
    target_user_id: Uuid,
) -> Result<(), AuthError> {
    ensure_user_management_allowed(db, actor_id, target_user_id).await?;
    if scope_department_id.is_some() {
        return Ok(());
    }
    let actor = PermissionGrants::load(db, actor_id).await?;
    if actor.is_super_admin()
        || actor.holds(PERMISSION_MCP_ADMIN, DepartmentScope::OrgWide)
        || !connector_rules_use_role(db, role).await?
    {
        return Ok(());
    }
    Err(deny(
        db,
        actor_id,
        RoleChangeDenial::ConnectorAdminOnly,
        Some(role.id),
        Some(target_user_id),
        None,
    )
    .await)
}

pub async fn ensure_user_unassignment_allowed<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    target_user_id: Option<Uuid>,
) -> Result<(), AuthError> {
    let actor = PermissionGrants::load(db, actor_id).await?;
    match check_user_unassignment(&actor) {
        Ok(()) => Ok(()),
        Err(denial) => Err(deny(db, actor_id, denial, None, target_user_id, None).await),
    }
}

async fn deny<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    denial: RoleChangeDenial,
    role_id: Option<Uuid>,
    user_id: Option<Uuid>,
    scope_department_id: Option<Uuid>,
) -> AuthError {
    let missing_permissions = match &denial {
        RoleChangeDenial::MissingRolePermissions(missing) => missing.clone(),
        _ => Vec::new(),
    };
    if let Some(payload) = build_audit_payload(RoleChangeDeniedPayload {
        reason: denial.to_string(),
        role_id,
        user_id,
        scope_department_id,
        missing_permissions,
    }) {
        let _ = record_auth_event(db, "auth.permission_denied", Some(actor_id), payload).await;
    }
    AuthError::PermissionDenied
}

// What a change takes from the organization's active Super Admins.
#[derive(Debug, Clone, Copy)]
pub enum SuperAdminLoss<'a> {
    User(Uuid),
    Assignment(Uuid),
    Assignments(&'a [Uuid]),
}

// Grants are (assignment id, user id) of active org-wide Super Admins. An organization that
// already has none is left to recover rather than blocked.
fn keeps_active_super_admin(grants: &[(Uuid, Uuid)], loss: SuperAdminLoss<'_>) -> bool {
    grants.is_empty()
        || grants.iter().any(|&(assignment_id, user_id)| match loss {
            SuperAdminLoss::User(id) => user_id != id,
            SuperAdminLoss::Assignment(id) => assignment_id != id,
            SuperAdminLoss::Assignments(ids) => !ids.contains(&assignment_id),
        })
}

// Call inside the change's transaction: the grants stay locked until it commits, so two Super
// Admins can't remove each other at once. NO KEY UPDATE leaves role assignment inserts unblocked.
pub async fn ensure_active_super_admin_remains<C: ConnectionTrait>(
    conn: &C,
    loss: SuperAdminLoss<'_>,
) -> Result<(), AuthError> {
    let grants: Vec<(Uuid, Uuid)> = user_role_assignments::Entity::find()
        .select_only()
        .column(user_role_assignments::Column::Id)
        .column(user_role_assignments::Column::UserId)
        .join(
            JoinType::InnerJoin,
            user_role_assignments::Relation::Roles.def(),
        )
        .join(
            JoinType::InnerJoin,
            user_role_assignments::Relation::Users.def(),
        )
        .filter(roles::Column::Name.eq(ROLE_SUPER_ADMIN))
        .filter(user_role_assignments::Column::ScopeDepartmentId.is_null())
        .filter(users::Column::Status.eq(UserStatus::Active))
        .lock(LockType::NoKeyUpdate)
        .into_tuple()
        .all(conn)
        .await
        .map_err(|e| {
            eprintln!("super admin lookup error: {e}");
            AuthError::DbTimeout
        })?;
    if keeps_active_super_admin(&grants, loss) {
        Ok(())
    } else {
        Err(AuthError::LastActiveSuperAdmin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::permissions::{
            PERMISSION_CHATS_SHARE, ROLE_DEPARTMENT_ADMIN, ROLE_FINANCE_ADMIN, ROLE_HR_ADMIN,
            ROLE_IT_ADMIN, ROLE_OBSERVER,
        },
        services::permission_grants::tests::{grant, role},
    };

    fn keys(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn super_admin() -> PermissionGrants {
        PermissionGrants::from_rows(
            &[role(ROLE_SUPER_ADMIN, None)],
            vec![
                grant("roles:assign", true, None),
                grant("users:manage", true, None),
            ],
        )
    }

    fn org_wide_hr_admin() -> PermissionGrants {
        PermissionGrants::from_rows(
            &[role("HR Admin", None)],
            vec![
                grant("roles:assign", true, None),
                grant("users:view", true, None),
                grant("users:manage", true, None),
            ],
        )
    }

    fn scoped_assigner(scope: &str) -> PermissionGrants {
        PermissionGrants::from_rows(
            &[role("Department Lead", Some(Uuid::new_v4()))],
            vec![
                grant("roles:assign", true, Some(scope)),
                grant("users:view", true, Some(scope)),
                grant("users:manage", true, Some(scope)),
            ],
        )
    }

    fn request<'a>(
        role_name: &'a str,
        role_permissions: &'a [String],
        scope: DepartmentScope<'a>,
        user_department: DepartmentScope<'a>,
    ) -> RoleAssignmentRequest<'a> {
        RoleAssignmentRequest {
            role_name,
            role_permissions,
            scope,
            user_department,
        }
    }

    #[test]
    fn super_admin_can_grant_super_admin_org_wide() {
        let permissions = keys(&["roles:manage", "system:maintain"]);
        let result = check_role_assignment(
            &super_admin(),
            &request(
                ROLE_SUPER_ADMIN,
                &permissions,
                DepartmentScope::OrgWide,
                DepartmentScope::OrgWide,
            ),
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn org_wide_assigner_who_is_not_super_admin_cannot_grant_super_admin() {
        let permissions = keys(&["users:view"]);
        let result = check_role_assignment(
            &org_wide_hr_admin(),
            &request(
                ROLE_SUPER_ADMIN,
                &permissions,
                DepartmentScope::OrgWide,
                DepartmentScope::Department("a"),
            ),
        );
        assert_eq!(result, Err(RoleChangeDenial::SuperAdminOnly));
    }

    #[test]
    fn scoped_super_admin_assignment_cannot_grant_super_admin() {
        let grants = PermissionGrants::from_rows(
            &[role(ROLE_SUPER_ADMIN, Some(Uuid::new_v4()))],
            vec![grant("roles:assign", true, Some("a"))],
        );
        let permissions = keys(&[]);
        let result = check_role_assignment(
            &grants,
            &request(
                ROLE_SUPER_ADMIN,
                &permissions,
                DepartmentScope::Department("a"),
                DepartmentScope::Department("a"),
            ),
        );
        assert_eq!(result, Err(RoleChangeDenial::SuperAdminOnly));
    }

    #[test]
    fn scoped_assigner_cannot_create_org_wide_assignment() {
        let permissions = keys(&["users:view"]);
        let result = check_role_assignment(
            &scoped_assigner("a.b"),
            &request(
                "Observer",
                &permissions,
                DepartmentScope::OrgWide,
                DepartmentScope::Department("a.b"),
            ),
        );
        assert_eq!(result, Err(RoleChangeDenial::ScopeOutsideAssignerScope));
    }

    #[test]
    fn scoped_assigner_cannot_scope_assignment_outside_subtree() {
        let permissions = keys(&["users:view"]);
        let result = check_role_assignment(
            &scoped_assigner("a.b"),
            &request(
                "Observer",
                &permissions,
                DepartmentScope::Department("a.c"),
                DepartmentScope::Department("a.b"),
            ),
        );
        assert_eq!(result, Err(RoleChangeDenial::ScopeOutsideAssignerScope));

        let parent = check_role_assignment(
            &scoped_assigner("a.b"),
            &request(
                "Observer",
                &permissions,
                DepartmentScope::Department("a"),
                DepartmentScope::Department("a.b"),
            ),
        );
        assert_eq!(parent, Err(RoleChangeDenial::ScopeOutsideAssignerScope));
    }

    #[test]
    fn scoped_assigner_can_grant_held_permissions_inside_subtree() {
        let permissions = keys(&["users:view", "users:manage"]);
        let result = check_role_assignment(
            &scoped_assigner("a.b"),
            &request(
                "Team Lead",
                &permissions,
                DepartmentScope::Department("a.b.c"),
                DepartmentScope::Department("a.b.c.d"),
            ),
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn scoped_assigner_cannot_assign_roles_to_user_outside_scope() {
        let permissions = keys(&["users:view"]);
        let outside = check_role_assignment(
            &scoped_assigner("a.b"),
            &request(
                "Observer",
                &permissions,
                DepartmentScope::Department("a.b"),
                DepartmentScope::Department("a.c"),
            ),
        );
        assert_eq!(outside, Err(RoleChangeDenial::UserOutsideAssignerScope));

        let unassigned = check_role_assignment(
            &scoped_assigner("a.b"),
            &request(
                "Observer",
                &permissions,
                DepartmentScope::Department("a.b"),
                DepartmentScope::OrgWide,
            ),
        );
        assert_eq!(unassigned, Err(RoleChangeDenial::UserOutsideAssignerScope));
    }

    #[test]
    fn assigner_cannot_grant_role_carrying_permissions_they_lack() {
        let permissions = keys(&["departments:manage", "budget:allocate", "users:manage"]);
        let result = check_role_assignment(
            &scoped_assigner("a"),
            &request(
                ROLE_DEPARTMENT_ADMIN,
                &permissions,
                DepartmentScope::Department("a"),
                DepartmentScope::Department("a"),
            ),
        );
        assert_eq!(
            result,
            Err(RoleChangeDenial::MissingRolePermissions(keys(&[
                "budget:allocate",
                "departments:manage",
            ])))
        );
    }

    #[test]
    fn org_wide_non_scopeable_permission_is_needed_even_for_scoped_grants() {
        let grants = PermissionGrants::from_rows(
            &[],
            vec![
                grant("roles:assign", true, Some("a")),
                grant("sso_providers:manage", false, Some("a")),
            ],
        );
        let permissions = keys(&["sso_providers:manage"]);
        let result = check_role_assignment(
            &grants,
            &request(
                "IT Admin",
                &permissions,
                DepartmentScope::Department("a"),
                DepartmentScope::Department("a"),
            ),
        );
        assert_eq!(
            result,
            Err(RoleChangeDenial::MissingRolePermissions(keys(&[
                "sso_providers:manage"
            ])))
        );
    }

    #[test]
    fn super_admin_may_grant_permissions_missing_from_their_own_roles() {
        let permissions = keys(&["skills:manage"]);
        let result = check_role_assignment(
            &super_admin(),
            &request(
                "Skills Curator",
                &permissions,
                DepartmentScope::Department("a"),
                DepartmentScope::Department("b"),
            ),
        );
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn assigner_without_roles_assign_is_denied_at_any_scope() {
        let grants = PermissionGrants::from_rows(&[], vec![grant("users:manage", true, None)]);
        let permissions = keys(&[]);
        let result = check_role_assignment(
            &grants,
            &request(
                "User",
                &permissions,
                DepartmentScope::Department("a"),
                DepartmentScope::Department("a"),
            ),
        );
        assert_eq!(result, Err(RoleChangeDenial::ScopeOutsideAssignerScope));
    }

    #[test]
    fn role_editor_cannot_add_permissions_they_do_not_hold_org_wide() {
        let grants = PermissionGrants::from_rows(
            &[],
            vec![
                grant("roles:manage", false, None),
                grant("users:view", true, Some("a")),
            ],
        );
        assert_eq!(
            check_role_definition(&grants, &keys(&["roles:manage"])),
            Ok(())
        );
        assert_eq!(
            check_role_definition(&grants, &keys(&["users:view", "system:maintain"])),
            Err(RoleChangeDenial::MissingRolePermissions(keys(&[
                "system:maintain",
                "users:view",
            ])))
        );
        assert_eq!(
            check_role_definition(&super_admin(), &keys(&["system:maintain"])),
            Ok(())
        );
    }

    #[test]
    fn changed_permissions_lists_additions_and_removals_but_not_kept_ones() {
        let existing = keys(&["users:view", "users:manage"]);
        let requested = keys(&["users:view", "budget:view", "budget:view"]);
        assert_eq!(
            changed_permissions(&existing, &requested),
            keys(&["budget:view", "users:manage"])
        );
        assert!(changed_permissions(&existing, &existing).is_empty());
    }

    fn role_model(name: &str, is_system: bool) -> roles::Model {
        roles::Model {
            id: Uuid::new_v4(),
            name: name.to_string(),
            is_system,
            created_at: Default::default(),
            updated_at: Default::default(),
        }
    }

    #[test]
    fn only_the_member_features_of_the_user_role_are_editable() {
        for name in [
            ROLE_SUPER_ADMIN,
            ROLE_HR_ADMIN,
            ROLE_FINANCE_ADMIN,
            ROLE_IT_ADMIN,
            ROLE_DEPARTMENT_ADMIN,
            ROLE_OBSERVER,
        ] {
            let role = role_model(name, true);
            for new_name in [None, Some(name), Some("Renamed")] {
                assert_eq!(
                    check_role_update(&role, new_name, &[]),
                    Err(RoleChangeDenial::SystemRoleFixed)
                );
            }
        }
        let user = role_model(ROLE_USER, true);
        let sharing = keys(&[PERMISSION_CHATS_SHARE]);
        assert_eq!(check_role_update(&user, None, &sharing), Ok(()));
        assert_eq!(check_role_update(&user, Some(ROLE_USER), &sharing), Ok(()));
        assert_eq!(
            check_role_update(&user, Some("Member"), &sharing),
            Err(RoleChangeDenial::SystemRoleNameFixed)
        );
        assert_eq!(
            check_role_update(&user, None, &keys(&[PERMISSION_CHATS_SHARE, "skills:view"])),
            Err(RoleChangeDenial::MemberFeaturesOnly)
        );
        assert_eq!(
            check_role_update(
                &role_model("Custom", false),
                Some("Renamed"),
                &keys(&["skills:view"])
            ),
            Ok(())
        );
    }

    #[test]
    fn super_admin_can_only_be_granted_org_wide() {
        assert_eq!(
            check_super_admin_grant_scope(ROLE_SUPER_ADMIN, None),
            Ok(())
        );
        assert_eq!(
            check_super_admin_grant_scope(ROLE_SUPER_ADMIN, Some(Uuid::new_v4())),
            Err(RoleChangeDenial::SuperAdminMustBeOrgWide)
        );
    }

    #[test]
    fn other_roles_may_still_be_granted_with_a_department_scope() {
        assert_eq!(
            check_super_admin_grant_scope("Department Admin", Some(Uuid::new_v4())),
            Ok(())
        );
        assert_eq!(check_super_admin_grant_scope("User", None), Ok(()));
    }

    #[test]
    fn denial_reasons_are_stable_audit_strings() {
        assert_eq!(
            RoleChangeDenial::SuperAdminOnly.to_string(),
            "super_admin_only"
        );
        assert_eq!(
            RoleChangeDenial::SuperAdminMustBeOrgWide.to_string(),
            "super_admin_must_be_org_wide"
        );
        assert_eq!(
            RoleChangeDenial::MissingRolePermissions(vec![]).to_string(),
            "missing_role_permissions"
        );
    }

    fn catalog() -> HashMap<String, Uuid> {
        HashMap::from([
            ("users:view".to_string(), Uuid::from_u128(1)),
            ("budget:view".to_string(), Uuid::from_u128(2)),
        ])
    }

    #[test]
    fn permission_keys_resolve_in_request_order() {
        assert_eq!(
            match_permission_keys(&catalog(), &keys(&["budget:view", "users:view"])).ok(),
            Some(vec![
                ("budget:view".to_string(), Uuid::from_u128(2)),
                ("users:view".to_string(), Uuid::from_u128(1)),
            ])
        );
    }

    #[test]
    fn a_repeated_permission_key_is_kept_once() {
        assert_eq!(
            match_permission_keys(&catalog(), &keys(&["users:view", "users:view"])).ok(),
            Some(vec![("users:view".to_string(), Uuid::from_u128(1))])
        );
    }

    #[test]
    fn an_unknown_permission_key_rejects_the_whole_list() {
        assert!(matches!(
            match_permission_keys(&catalog(), &keys(&["users:view", "nope:nope"])),
            Err(AuthError::ResourceNotFound)
        ));
    }

    #[test]
    fn hr_assigns_only_the_roles_on_its_list() {
        let more_than_hr_holds = keys(&["budget:allocate", "audit_logs:view"]);
        let assign = |role_name| {
            check_role_assignment(
                &org_wide_hr_admin(),
                &request(
                    role_name,
                    &more_than_hr_holds,
                    DepartmentScope::Department("a"),
                    DepartmentScope::Department("a"),
                ),
            )
        };
        for name in [ROLE_DEPARTMENT_ADMIN, ROLE_OBSERVER, ROLE_USER] {
            assert_eq!(assign(name), Ok(()));
        }
        for name in [ROLE_HR_ADMIN, ROLE_FINANCE_ADMIN, ROLE_IT_ADMIN, "Custom"] {
            assert_eq!(assign(name), Err(RoleChangeDenial::RoleNotAssignable));
        }
        assert_eq!(
            assign(ROLE_SUPER_ADMIN),
            Err(RoleChangeDenial::SuperAdminOnly)
        );
    }

    #[test]
    fn hr_manages_the_people_whose_roles_it_can_assign() {
        let with_role = |name: &str| {
            PermissionGrants::from_rows(
                &[role(ROLE_USER, None), role(name, None)],
                vec![grant("audit_logs:view", false, None)],
            )
        };
        assert_eq!(
            check_user_management(&org_wide_hr_admin(), &with_role(ROLE_OBSERVER)),
            Ok(())
        );
        for name in [ROLE_IT_ADMIN, ROLE_FINANCE_ADMIN, "Custom"] {
            assert_eq!(
                check_user_management(&org_wide_hr_admin(), &with_role(name)),
                Err(RoleChangeDenial::MissingRolePermissions(keys(&[
                    "audit_logs:view"
                ])))
            );
        }
    }

    fn plain_user() -> PermissionGrants {
        PermissionGrants::from_rows(&[role("User", None)], vec![grant("chat:use", true, None)])
    }

    fn scoped_admin_who_is_also_a_user(scope: &str) -> PermissionGrants {
        PermissionGrants::from_rows(
            &[
                role("User", None),
                role(ROLE_DEPARTMENT_ADMIN, Some(Uuid::new_v4())),
            ],
            vec![
                grant("chat:use", true, None),
                grant("users:manage", true, Some(scope)),
                grant("users:view", true, Some(scope)),
            ],
        )
    }

    #[test]
    fn a_scoped_admin_can_manage_a_plain_member() {
        assert_eq!(
            check_user_management(&scoped_admin_who_is_also_a_user("a"), &plain_user()),
            Ok(())
        );
    }

    #[test]
    fn a_scoped_manager_cannot_unassign_a_plain_member() {
        let actor = scoped_admin_who_is_also_a_user("a");
        assert!(actor.holds(PERMISSION_USERS_MANAGE, DepartmentScope::Department("a.b")));
        assert_eq!(check_user_management(&actor, &plain_user()), Ok(()));
        assert_eq!(
            check_user_unassignment(&actor),
            Err(RoleChangeDenial::UserOutsideAssignerScope)
        );
    }

    #[test]
    fn a_scoped_manager_cannot_unassign_itself() {
        let actor = scoped_admin_who_is_also_a_user("a");
        assert_eq!(check_user_management(&actor, &actor), Ok(()));
        assert_eq!(
            check_user_unassignment(&actor),
            Err(RoleChangeDenial::UserOutsideAssignerScope)
        );
    }

    #[test]
    fn an_org_wide_manager_can_unassign_a_member() {
        let actor = PermissionGrants::from_rows(
            &[role("HR Admin", None), role("User", None)],
            vec![
                grant("roles:assign", true, None),
                grant("users:view", true, None),
                grant(PERMISSION_USERS_MANAGE, true, None),
                grant("chat:use", true, None),
            ],
        );
        assert_eq!(check_user_management(&actor, &plain_user()), Ok(()));
        assert_eq!(check_user_unassignment(&actor), Ok(()));
    }

    #[test]
    fn an_org_wide_super_admin_can_unassign_itself_or_a_member() {
        let actor = super_admin();
        assert_eq!(check_user_management(&actor, &actor), Ok(()));
        assert_eq!(check_user_management(&actor, &plain_user()), Ok(()));
        assert_eq!(check_user_unassignment(&actor), Ok(()));
        let role_only = PermissionGrants::from_rows(&[role(ROLE_SUPER_ADMIN, None)], vec![]);
        assert_eq!(check_user_unassignment(&role_only), Ok(()));
    }

    #[test]
    fn a_scoped_super_admin_cannot_unassign_users() {
        let actor = PermissionGrants::from_rows(
            &[role(ROLE_SUPER_ADMIN, Some(Uuid::new_v4()))],
            vec![grant(PERMISSION_USERS_MANAGE, true, Some("a"))],
        );
        assert_eq!(
            check_user_unassignment(&actor),
            Err(RoleChangeDenial::UserOutsideAssignerScope)
        );
    }

    #[test]
    fn a_scoped_admin_can_manage_a_peer_admin_of_its_department() {
        assert_eq!(
            check_user_management(
                &scoped_admin_who_is_also_a_user("a"),
                &scoped_admin_who_is_also_a_user("a.b")
            ),
            Ok(())
        );
    }

    #[test]
    fn only_an_org_wide_super_admin_manages_a_super_admin() {
        assert_eq!(
            check_user_management(&scoped_admin_who_is_also_a_user("a"), &super_admin()),
            Err(RoleChangeDenial::SuperAdminOnly)
        );
        assert_eq!(
            check_user_management(&org_wide_hr_admin(), &super_admin()),
            Err(RoleChangeDenial::SuperAdminOnly)
        );
        assert_eq!(
            check_user_management(&super_admin(), &super_admin()),
            Ok(())
        );
    }

    #[test]
    fn a_scoped_admin_cannot_manage_a_user_with_org_wide_rights_it_lacks() {
        assert_eq!(
            check_user_management(&scoped_admin_who_is_also_a_user("a"), &org_wide_hr_admin()),
            Err(RoleChangeDenial::MissingRolePermissions(keys(&[
                "roles:assign",
                "users:manage",
                "users:view"
            ])))
        );
    }

    #[test]
    fn a_scoped_admin_cannot_manage_a_user_with_rights_in_another_department() {
        assert_eq!(
            check_user_management(
                &scoped_admin_who_is_also_a_user("a"),
                &scoped_admin_who_is_also_a_user("b")
            ),
            Err(RoleChangeDenial::MissingRolePermissions(keys(&[
                "users:manage",
                "users:view"
            ])))
        );
    }

    #[test]
    fn a_scoped_grant_of_a_permission_that_cannot_be_scoped_grants_nothing_to_protect() {
        let target = PermissionGrants::from_rows(
            &[role("Odd", Some(Uuid::new_v4()))],
            vec![grant("system:maintain", false, Some("b"))],
        );
        assert_eq!(
            check_user_management(&scoped_admin_who_is_also_a_user("a"), &target),
            Ok(())
        );
    }

    #[test]
    fn the_last_active_super_admin_cannot_be_removed() {
        let (owner, owner_grant) = (Uuid::new_v4(), Uuid::new_v4());
        let (other, other_grant) = (Uuid::new_v4(), Uuid::new_v4());
        let alone = [(owner_grant, owner)];
        assert!(!keeps_active_super_admin(
            &alone,
            SuperAdminLoss::User(owner)
        ));
        assert!(!keeps_active_super_admin(
            &alone,
            SuperAdminLoss::Assignment(owner_grant)
        ));
        assert!(keeps_active_super_admin(
            &alone,
            SuperAdminLoss::User(other)
        ));
        let two = [(owner_grant, owner), (other_grant, other)];
        assert!(keeps_active_super_admin(&two, SuperAdminLoss::User(owner)));
        assert!(keeps_active_super_admin(
            &two,
            SuperAdminLoss::Assignment(owner_grant)
        ));
        let doubly_granted = [(owner_grant, owner), (other_grant, owner)];
        assert!(!keeps_active_super_admin(
            &doubly_granted,
            SuperAdminLoss::User(owner)
        ));
        assert!(keeps_active_super_admin(
            &doubly_granted,
            SuperAdminLoss::Assignment(owner_grant)
        ));
        assert!(keeps_active_super_admin(&[], SuperAdminLoss::User(owner)));
        let both = [two[0].0, two[1].0];
        assert!(!keeps_active_super_admin(
            &two,
            SuperAdminLoss::Assignments(&both)
        ));
        assert!(keeps_active_super_admin(
            &two,
            SuperAdminLoss::Assignments(&both[..1])
        ));
    }

    mod editing_built_in_roles {
        use super::*;
        use axum::{
            Json,
            extract::{Path, State},
        };
        use sea_orm::{ConnectionTrait, TransactionTrait};

        use crate::{
            auth::claims::Claims,
            dto::admin_roles::{RoleDto, RoleUpdateRequest},
            handlers::{admin_roles, me},
            services::{
                department_helpers::tests::security_test_settings, role_definitions,
                test_database::FreshDatabase,
            },
            state::{AppState, SharedState},
        };

        struct Workspace {
            fresh: FreshDatabase,
            state: SharedState,
            owner: Uuid,
            hr: Uuid,
            member: Uuid,
        }

        fn claims(user_id: Uuid) -> Claims {
            Claims {
                sub: "tester".into(),
                name: None,
                user_id,
                exp: usize::MAX,
            }
        }

        fn sorted(mut values: Vec<String>) -> Vec<String> {
            values.sort_unstable();
            values
        }

        impl Workspace {
            async fn create() -> Self {
                let fresh = FreshDatabase::create().await;
                let [owner, hr, member] = std::array::from_fn(|_| Uuid::new_v4());
                let mut sql = String::new();
                for (id, name, role) in [
                    (owner, "owner", ROLE_SUPER_ADMIN),
                    (hr, "hr", ROLE_HR_ADMIN),
                    (member, "member", ROLE_USER),
                ] {
                    sql.push_str(&format!(
                        r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                             VALUES ('{id}', 'active', '{name}@example.invalid', true, false, now(), now(), now());
                           INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                             SELECT gen_random_uuid(), '{id}', id, NULL, '{id}', now(), now() FROM roles WHERE name = '{role}';"#
                    ));
                }
                fresh.db.execute_unprepared(&sql).await.expect("fixture");
                let state = AppState::for_tests(
                    fresh.db.clone(),
                    security_test_settings("postgres://unused".into()),
                );
                Self {
                    fresh,
                    state,
                    owner,
                    hr,
                    member,
                }
            }

            async fn role(&self, name: &str) -> roles::Model {
                roles::Entity::find()
                    .filter(roles::Column::Name.eq(name))
                    .one(&self.fresh.db)
                    .await
                    .unwrap()
                    .expect("role")
            }

            async fn grant(&self, role: &str, permission: &str) {
                self.fresh
                    .db
                    .execute_unprepared(&format!(
                        r#"INSERT INTO role_permissions ("roleId", "permissionId")
                             SELECT r.id, p.id FROM roles r, permissions p
                             WHERE r.name = '{role}' AND p.domain || ':' || p.action = '{permission}'"#
                    ))
                    .await
                    .expect("grant");
            }

            async fn custom_role(&self, name: &str, permissions: &[&str]) -> Uuid {
                let id = Uuid::new_v4();
                self.fresh
                    .db
                    .execute_unprepared(&format!(
                        r#"INSERT INTO roles (id, name, "isSystem", "createdAt", "updatedAt")
                             VALUES ('{id}', '{name}', false, now(), now())"#
                    ))
                    .await
                    .expect("custom role");
                for permission in permissions {
                    self.grant(name, permission).await;
                }
                id
            }

            async fn permissions_of(&self, name: &str) -> Vec<String> {
                let role = self.role(name).await;
                sorted(
                    load_role_permission_keys(&self.fresh.db, role.id)
                        .await
                        .unwrap(),
                )
            }

            async fn update(
                &self,
                actor: Uuid,
                role: &str,
                name: Option<&str>,
                permissions: Option<Vec<String>>,
            ) -> Result<RoleDto, AuthError> {
                let role = self.role(role).await;
                admin_roles::update_role(
                    claims(actor),
                    State(self.state.clone()),
                    Path(role.id),
                    Json(RoleUpdateRequest {
                        name: name.map(str::to_string),
                        permissions,
                    }),
                )
                .await
                .map(|(_, Json(role))| role)
            }

            async fn delete(&self, actor: Uuid, role: &str) -> Result<(), AuthError> {
                let role = self.role(role).await;
                admin_roles::delete_role(claims(actor), State(self.state.clone()), Path(role.id))
                    .await
                    .map(|_| ())
            }

            async fn shown_permissions(&self, user: Uuid) -> serde_json::Value {
                let (_, Json(me)) = me::get_my_permissions(claims(user), State(self.state.clone()))
                    .await
                    .expect("effective permissions");
                me.permissions
            }
        }

        #[tokio::test]
        #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
        async fn nobody_changes_an_admin_role_or_turns_user_into_one() {
            let w = Workspace::create().await;
            for name in [
                ROLE_SUPER_ADMIN,
                ROLE_HR_ADMIN,
                ROLE_FINANCE_ADMIN,
                ROLE_IT_ADMIN,
                ROLE_DEPARTMENT_ADMIN,
                ROLE_OBSERVER,
            ] {
                let before = w.permissions_of(name).await;
                for (new_name, permissions) in [
                    (None, Some(Vec::new())),
                    (Some(name), Some(before.clone())),
                    (Some("Renamed"), None),
                ] {
                    assert!(
                        matches!(
                            w.update(w.owner, name, new_name, permissions).await,
                            Err(AuthError::PermissionDenied)
                        ),
                        "{name} should be fixed"
                    );
                }
                assert!(matches!(
                    w.delete(w.owner, name).await,
                    Err(AuthError::PermissionDenied)
                ));
                assert_eq!(w.permissions_of(name).await, before);
            }
            for (new_name, permissions) in [
                (None, Some(keys(&["chats:share", "skills:view"]))),
                (Some("Member"), None),
            ] {
                assert!(matches!(
                    w.update(w.owner, ROLE_USER, new_name, permissions).await,
                    Err(AuthError::PermissionDenied)
                ));
            }
            assert!(matches!(
                w.delete(w.owner, ROLE_USER).await,
                Err(AuthError::PermissionDenied)
            ));
            assert_eq!(w.permissions_of(ROLE_USER).await, keys(&["chats:share"]));
            w.fresh.remove().await;
        }

        #[tokio::test]
        #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
        async fn switching_a_member_feature_takes_effect_for_people_who_already_hold_user() {
            let w = Workspace::create().await;
            assert!(w.shown_permissions(w.member).await["chats:share"].is_string());
            for on in [false, true] {
                let wanted = keys(if on { &["chats:share"] } else { &[] });
                let saved = w
                    .update(w.owner, ROLE_USER, Some(ROLE_USER), Some(wanted.clone()))
                    .await
                    .expect("update");
                assert!(saved.is_system);
                assert_eq!(saved.permissions, wanted);
                let shown = w.shown_permissions(w.member).await;
                assert_eq!(shown.get("chats:share").is_some(), on);
                let grants = PermissionGrants::load(&w.fresh.db, w.member).await.unwrap();
                assert_eq!(grants.holds("chats:share", DepartmentScope::OrgWide), on);
            }
            w.fresh.remove().await;
        }

        // `hr` may edit roles but holds no system:maintain. While its change waits, the owner adds
        // that permission to the role, so the change must be judged against the new role.
        #[tokio::test]
        #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
        async fn an_edit_that_waited_is_checked_against_the_role_as_it_is_now() {
            let w = Workspace::create().await;
            let pool = w.fresh.single_connection().await;
            w.grant(ROLE_HR_ADMIN, "roles:manage").await;
            let edited = w.custom_role("Edited", &["users:view"]).await;
            let deleted = w.custom_role("Deleted", &[]).await;
            let request = || RoleUpdateRequest {
                name: None,
                permissions: Some(keys(&["roles:assign"])),
            };
            role_definitions::update_role(&pool, w.hr, edited, request())
                .await
                .expect("one connection is enough");

            for role_id in [edited, deleted] {
                let owner_edit = w.fresh.db.begin().await.unwrap();
                owner_edit
                    .execute_unprepared(&format!(
                        r#"SELECT 1 FROM roles WHERE id = '{role_id}' FOR NO KEY UPDATE"#
                    ))
                    .await
                    .unwrap();
                let hr_change = async {
                    if role_id == deleted {
                        role_definitions::delete_role(&pool, w.hr, role_id).await
                    } else {
                        role_definitions::update_role(&pool, w.hr, role_id, request())
                            .await
                            .map(|_| ())
                    }
                };
                let (changed, _) = tokio::join!(hr_change, async {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    owner_edit
                        .execute_unprepared(&format!(
                            r#"INSERT INTO role_permissions ("roleId", "permissionId")
                                 SELECT '{role_id}', id FROM permissions WHERE domain = 'system' AND action = 'maintain'"#
                        ))
                        .await
                        .unwrap();
                    owner_edit.commit().await.unwrap();
                });
                assert!(
                    matches!(changed, Err(AuthError::PermissionDenied)),
                    "{changed:?}"
                );
                assert!(
                    load_role_permission_keys(&w.fresh.db, role_id)
                        .await
                        .unwrap()
                        .contains(&"system:maintain".to_string()),
                    "the owner's edit survives"
                );
            }
            pool.close().await.unwrap();
            w.fresh.remove().await;
        }

        #[tokio::test]
        #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
        async fn a_role_manager_cannot_add_remove_or_delete_permissions_they_lack() {
            let w = Workspace::create().await;
            assert!(matches!(
                w.update(w.hr, ROLE_USER, None, Some(Vec::new())).await,
                Err(AuthError::PermissionDenied)
            ));
            w.grant(ROLE_HR_ADMIN, "roles:manage").await;
            w.custom_role("Platform", &["system:maintain"]).await;
            w.custom_role("People", &["users:view"]).await;
            assert!(matches!(
                w.update(w.hr, "Platform", None, Some(Vec::new())).await,
                Err(AuthError::PermissionDenied)
            ));
            assert!(matches!(
                w.delete(w.hr, "Platform").await,
                Err(AuthError::PermissionDenied)
            ));
            assert_eq!(
                w.permissions_of("Platform").await,
                keys(&["system:maintain"])
            );
            assert!(matches!(
                w.update(
                    w.hr,
                    "People",
                    None,
                    Some(keys(&["users:view", "system:maintain"]))
                )
                .await,
                Err(AuthError::PermissionDenied)
            ));
            w.update(
                w.hr,
                "People",
                Some("Team leads"),
                Some(keys(&["users:view", "departments:view"])),
            )
            .await
            .expect("HR Admin holds departments:view");
            w.delete(w.hr, "Team leads")
                .await
                .expect("holds both permissions");
            w.fresh.remove().await;
        }
    }
}
