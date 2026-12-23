// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction,
    EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set, TransactionTrait, sea_query::LockType,
};
use uuid::Uuid;

use crate::{
    auth::{
        error::{AuthError, AuthErrorDetailVariant},
        permissions::{
            PERMISSION_ROLES_ASSIGN, PERMISSION_ROLES_VIEW, ROLE_DEPARTMENT_ADMIN, ROLE_SUPER_ADMIN,
        },
    },
    dto::admin_roles::{
        FailedRoleOperation, RoleAssignmentPayload, RoleBatchError, RoleBatchFailureReason,
        RoleBatchOperationType, UserRoleAssignmentBatchRequest, UserRoleAssignmentBatchResponse,
        UserRoleAssignmentDto,
    },
    models::{departments, roles, user_role_assignments, users, users::UserStatus},
    services::{
        auth_audit::record_required_auth_event,
        authorization::{AuthorizationService, PermissionScopeMode},
        role_assignment::{
            SuperAdminLoss, ensure_active_super_admin_remains, ensure_role_assignment_allowed,
            ensure_role_grant_allowed, ensure_role_holder_change_allowed,
            ensure_user_management_allowed,
        },
    },
};

const MAX_OPERATIONS: usize = 100;

pub struct RoleBatchFailure {
    pub(crate) error: AuthError,
    pub(crate) operation: Option<FailedRoleOperation>,
}

impl From<AuthError> for RoleBatchFailure {
    fn from(error: AuthError) -> Self {
        Self {
            error,
            operation: None,
        }
    }
}

impl IntoResponse for RoleBatchFailure {
    fn into_response(self) -> Response {
        let (status, detail) = self.error.to_detail();
        let body = RoleBatchError {
            detail: AuthErrorDetailVariant::Rich(detail),
            failed_operation: self.operation,
        };
        (status, Json(body)).into_response()
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Add {
        role_id: Uuid,
        scope: Option<Uuid>,
    },
    Remove {
        assignment_id: Uuid,
        role_id: Option<Uuid>,
        scope: Option<Uuid>,
    },
}

impl Operation {
    fn failed(self, error: AuthError, reason: RoleBatchFailureReason) -> RoleBatchFailure {
        let operation = match self {
            Operation::Add { role_id, scope } => FailedRoleOperation {
                operation: RoleBatchOperationType::Add,
                role_id: Some(role_id),
                scope_department_id: scope,
                assignment_id: None,
                reason,
            },
            Operation::Remove {
                assignment_id,
                role_id,
                scope,
            } => FailedRoleOperation {
                operation: RoleBatchOperationType::Remove,
                role_id,
                scope_department_id: scope,
                assignment_id: Some(assignment_id),
                reason,
            },
        };
        RoleBatchFailure {
            error,
            operation: Some(operation),
        }
    }

    // A refused check names the operation; a database failure is not the operation's fault.
    fn checked(self, error: AuthError) -> RoleBatchFailure {
        let reason = match error {
            AuthError::PermissionDenied => RoleBatchFailureReason::NotAllowed,
            AuthError::ResourceNotFound => match self {
                Operation::Add { .. } => RoleBatchFailureReason::DepartmentNotFound,
                Operation::Remove { .. } => RoleBatchFailureReason::AssignmentNotFound,
            },
            AuthError::LastActiveSuperAdmin => RoleBatchFailureReason::LastSuperAdmin,
            _ => return error.into(),
        };
        self.failed(error, reason)
    }
}

// Every operation the caller may perform, checked before anything is locked or written.
struct Checked {
    adds: Vec<(roles::Model, Option<Uuid>)>,
    removes: Vec<(user_role_assignments::Model, roles::Model)>,
}

// What the batch writes, decided under the user's lock against what they hold now.
struct Plan {
    adds: Vec<(roles::Model, Option<Uuid>)>,
    removes: Vec<(user_role_assignments::Model, roles::Model)>,
}

fn db_error(context: &'static str) -> impl FnOnce(sea_orm::DbErr) -> AuthError {
    move |e| {
        eprintln!("{context}: {e}");
        AuthError::DbTimeout
    }
}

fn unique<T: Copy + Eq + std::hash::Hash>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(*item))
        .collect()
}

// The checks of the single add and remove endpoints, for every operation; each includes whether
// the caller may manage this user. They run before any check of what the user holds, so a caller
// who may not make a change learns nothing about the user's roles from the answer. Denials are
// audited, so they run on the pool, not the batch's transaction.
async fn check<C: ConnectionTrait>(
    db: &C,
    actor_id: Uuid,
    user_id: Uuid,
    request: &UserRoleAssignmentBatchRequest,
) -> Result<Checked, RoleBatchFailure> {
    let adds = unique(
        request
            .add
            .iter()
            .map(|add| (add.role_id, add.scope_department_id)),
    );
    let removes = unique(request.remove.iter().copied());
    if (adds.is_empty() && removes.is_empty()) || adds.len() + removes.len() > MAX_OPERATIONS {
        return Err(AuthError::InvalidRequest { field: "add" }.into());
    }
    let authz = AuthorizationService::new(db);
    authz
        .ensure_permission(
            actor_id,
            PERMISSION_ROLES_ASSIGN,
            None,
            PermissionScopeMode::AllowAnyScope,
            Some(user_id),
        )
        .await?;
    find_user(db, user_id).await?;
    // Before any assignment is looked up, so whether one exists can't be told from the answer.
    if let Some(&assignment_id) = removes.first() {
        ensure_user_management_allowed(db, actor_id, user_id)
            .await
            .map_err(|error| {
                Operation::Remove {
                    assignment_id,
                    role_id: None,
                    scope: None,
                }
                .checked(error)
            })?;
    }

    let assignments: HashMap<Uuid, user_role_assignments::Model> =
        user_role_assignments::Entity::find()
            .filter(user_role_assignments::Column::UserId.eq(user_id))
            .filter(user_role_assignments::Column::Id.is_in(removes.clone()))
            .all(db)
            .await
            .map_err(db_error("batch assignments lookup"))?
            .into_iter()
            .map(|assignment| (assignment.id, assignment))
            .collect();
    let role_ids = unique(
        adds.iter()
            .map(|(role_id, _)| *role_id)
            .chain(assignments.values().map(|assignment| assignment.role_id)),
    );
    let roles: HashMap<Uuid, roles::Model> = roles::Entity::find()
        .filter(roles::Column::Id.is_in(role_ids))
        .all(db)
        .await
        .map_err(db_error("batch roles lookup"))?
        .into_iter()
        .map(|role| (role.id, role))
        .collect();
    let departments: HashSet<Uuid> = departments::Entity::find()
        .select_only()
        .column(departments::Column::Id)
        .filter(departments::Column::Id.is_in(adds.iter().filter_map(|(_, scope)| *scope)))
        .into_tuple::<Uuid>()
        .all(db)
        .await
        .map_err(db_error("batch departments lookup"))?
        .into_iter()
        .collect();

    let mut checked = Checked {
        adds: Vec::new(),
        removes: Vec::new(),
    };
    for assignment_id in removes {
        let Some(assignment) = assignments.get(&assignment_id) else {
            let operation = Operation::Remove {
                assignment_id,
                role_id: None,
                scope: None,
            };
            return Err(operation.failed(
                AuthError::ResourceNotFound,
                RoleBatchFailureReason::AssignmentNotFound,
            ));
        };
        let scope = assignment.scope_department_id;
        let operation = Operation::Remove {
            assignment_id,
            role_id: Some(assignment.role_id),
            scope,
        };
        let role = roles.get(&assignment.role_id).ok_or_else(|| {
            operation.failed(
                AuthError::ResourceNotFound,
                RoleBatchFailureReason::RoleNotFound,
            )
        })?;
        let checks = async {
            authz
                .ensure_permission(
                    actor_id,
                    PERMISSION_ROLES_ASSIGN,
                    scope,
                    PermissionScopeMode::RequireOrgWide,
                    Some(user_id),
                )
                .await?;
            ensure_role_assignment_allowed(db, actor_id, role, scope, &[user_id]).await?;
            ensure_role_holder_change_allowed(db, actor_id, role, scope, user_id).await
        };
        // A caller refused this removal is not told which role or scope it held.
        checks.await.map_err(|error| match error {
            AuthError::PermissionDenied => Operation::Remove {
                assignment_id,
                role_id: None,
                scope: None,
            }
            .checked(error),
            error => operation.checked(error),
        })?;
        checked.removes.push((assignment.clone(), role.clone()));
    }
    for (role_id, scope) in adds {
        let operation = Operation::Add { role_id, scope };
        let role = roles.get(&role_id).ok_or_else(|| {
            operation.failed(
                AuthError::ResourceNotFound,
                RoleBatchFailureReason::RoleNotFound,
            )
        })?;
        if scope.is_some_and(|department| !departments.contains(&department)) {
            return Err(operation.failed(
                AuthError::ResourceNotFound,
                RoleBatchFailureReason::DepartmentNotFound,
            ));
        }
        if role.name == ROLE_DEPARTMENT_ADMIN && scope.is_none() {
            return Err(operation.failed(
                AuthError::DbConflict,
                RoleBatchFailureReason::DepartmentRequired,
            ));
        }
        let checks = async {
            authz
                .ensure_permission(
                    actor_id,
                    PERMISSION_ROLES_ASSIGN,
                    scope,
                    PermissionScopeMode::RequireOrgWide,
                    Some(user_id),
                )
                .await?;
            ensure_role_grant_allowed(db, actor_id, role, scope, &[user_id]).await?;
            ensure_role_holder_change_allowed(db, actor_id, role, scope, user_id).await
        };
        checks.await.map_err(|error| operation.checked(error))?;
        checked.adds.push((role.clone(), scope));
    }
    Ok(checked)
}

async fn find_user<C: ConnectionTrait>(db: &C, user_id: Uuid) -> Result<(), AuthError> {
    users::Entity::find_by_id(user_id)
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .one(db)
        .await
        .map_err(db_error("batch user lookup"))?
        .map(|_| ())
        .ok_or(AuthError::ResourceNotFound)
}

// The caller's and the user's rows, in id order like department moves: batches touching either
// person take turns, and two admins changing each other's roles can't deadlock.
async fn lock_people(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    user_id: Uuid,
) -> Result<(), AuthError> {
    let locked: Vec<Uuid> = users::Entity::find()
        .select_only()
        .column(users::Column::Id)
        .filter(users::Column::Id.is_in(unique([actor_id, user_id])))
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .order_by_asc(users::Column::Id)
        .lock(LockType::NoKeyUpdate)
        .into_tuple()
        .all(txn)
        .await
        .map_err(db_error("batch user lock"))?;
    locked
        .contains(&user_id)
        .then_some(())
        .ok_or(AuthError::ResourceNotFound)
}

// Runs under lock_people, so two batches for the same user can't both pass the scope check below.
async fn settle(
    txn: &DatabaseTransaction,
    user_id: Uuid,
    checked: Checked,
) -> Result<Plan, RoleBatchFailure> {
    let held: HashMap<Uuid, user_role_assignments::Model> = user_role_assignments::Entity::find()
        .filter(user_role_assignments::Column::UserId.eq(user_id))
        .all(txn)
        .await
        .map_err(db_error("batch assignments lookup"))?
        .into_iter()
        .map(|assignment| (assignment.id, assignment))
        .collect();
    if let Some((assignment, role)) = checked
        .removes
        .iter()
        .find(|(assignment, _)| !held.contains_key(&assignment.id))
    {
        return Err(Operation::Remove {
            assignment_id: assignment.id,
            role_id: Some(role.id),
            scope: assignment.scope_department_id,
        }
        .failed(
            AuthError::ResourceNotFound,
            RoleBatchFailureReason::AssignmentNotFound,
        ));
    }
    let removed: HashSet<Uuid> = checked.removes.iter().map(|(a, _)| a.id).collect();
    let mut planned = Plan {
        adds: Vec::new(),
        removes: checked.removes,
    };
    for (role, scope) in checked.adds {
        match held
            .values()
            .find(|held| held.role_id == role.id && held.scope_department_id == scope)
        {
            Some(existing) if removed.contains(&existing.id) => {
                return Err(Operation::Add {
                    role_id: role.id,
                    scope,
                }
                .failed(
                    AuthError::DbConflict,
                    RoleBatchFailureReason::AddedAndRemoved,
                ));
            }
            Some(_) => {}
            None => planned.adds.push((role, scope)),
        }
    }
    let remaining = held
        .values()
        .filter(|assignment| !removed.contains(&assignment.id))
        .map(|assignment| (assignment.role_id, assignment.scope_department_id))
        .chain(planned.adds.iter().map(|(role, scope)| (role.id, *scope)));
    if let Some(role_id) = scope_conflict(remaining, &planned) {
        return Err(conflict(
            &planned,
            role_id,
            RoleBatchFailureReason::ScopeConflict,
        ));
    }
    Ok(planned)
}

fn conflict(planned: &Plan, role_id: Uuid, reason: RoleBatchFailureReason) -> RoleBatchFailure {
    let scope = planned
        .adds
        .iter()
        .find(|(role, _)| role.id == role_id)
        .and_then(|(_, scope)| *scope);
    Operation::Add { role_id, scope }.failed(AuthError::DbConflict, reason)
}

// The answer lists only what the caller could see on their own: everything with org-wide role
// access, otherwise the assignments in departments where they may assign roles.
async fn visible_assignments(
    db: &DatabaseConnection,
    actor_id: Uuid,
    assignments: Vec<UserRoleAssignmentDto>,
) -> Result<Vec<UserRoleAssignmentDto>, AuthError> {
    let authz = AuthorizationService::new(db);
    if authz
        .holds_org_wide(actor_id, PERMISSION_ROLES_VIEW)
        .await?
        || authz
            .holds_org_wide(actor_id, PERMISSION_ROLES_ASSIGN)
            .await?
    {
        return Ok(assignments);
    }
    let mut allowed = HashMap::new();
    for scope in unique(assignments.iter().filter_map(|a| a.scope_department_id)) {
        let assigns = authz
            .user_has_permission(
                actor_id,
                PERMISSION_ROLES_ASSIGN,
                Some(scope),
                PermissionScopeMode::RequireOrgWide,
            )
            .await?;
        allowed.insert(scope, assigns);
    }
    Ok(assignments
        .into_iter()
        .filter(|assignment| {
            assignment
                .scope_department_id
                .is_some_and(|scope| allowed.get(&scope).copied().unwrap_or_default())
        })
        .collect())
}

// A role is held either for all departments or for specific ones. Only roles this batch adds
// are checked, so a user who already holds both can still be cleaned up one step at a time.
fn scope_conflict(
    assignments: impl IntoIterator<Item = (Uuid, Option<Uuid>)>,
    planned: &Plan,
) -> Option<Uuid> {
    let added: HashSet<Uuid> = planned.adds.iter().map(|(role, _)| role.id).collect();
    let mut kinds: HashMap<Uuid, (bool, bool)> = HashMap::new();
    for (role_id, scope) in assignments {
        if !added.contains(&role_id) {
            continue;
        }
        let kind = kinds.entry(role_id).or_default();
        match scope {
            None => kind.0 = true,
            Some(_) => kind.1 = true,
        }
    }
    planned
        .adds
        .iter()
        .map(|(role, _)| role.id)
        .find(|role_id| kinds.get(role_id).is_some_and(|&(all, some)| all && some))
}

async fn assignments_of<C: ConnectionTrait>(
    db: &C,
    user_id: Uuid,
) -> Result<Vec<UserRoleAssignmentDto>, AuthError> {
    let assignments = user_role_assignments::Entity::find()
        .filter(user_role_assignments::Column::UserId.eq(user_id))
        .find_also_related(roles::Entity)
        .all(db)
        .await
        .map_err(db_error("batch assignments reload"))?;
    Ok(assignments
        .into_iter()
        .map(|(assignment, role)| UserRoleAssignmentDto {
            id: assignment.id,
            role_id: assignment.role_id,
            role_name: role.map(|role| role.name).unwrap_or_default(),
            scope_department_id: assignment.scope_department_id,
            assigned_by: assignment.assigned_by,
            created_at: assignment.created_at,
        })
        .collect())
}

pub async fn apply_role_batch(
    db: &DatabaseConnection,
    actor_id: Uuid,
    user_id: Uuid,
    request: UserRoleAssignmentBatchRequest,
) -> Result<UserRoleAssignmentBatchResponse, RoleBatchFailure> {
    check(db, actor_id, user_id, &request).await?;
    let txn = db.begin().await.map_err(db_error("batch transaction"))?;
    lock_people(&txn, actor_id, user_id).await?;
    // Access can change between the first check and the lock, so the batch is decided again here.
    let checked = match check(&txn, actor_id, user_id, &request).await {
        Ok(checked) => checked,
        Err(failure) => {
            // Only denial audit events are written so far; they must outlive the refusal.
            let _ = txn.commit().await;
            return Err(failure);
        }
    };
    let planned = settle(&txn, user_id, checked).await?;
    let now = Utc::now();
    let mut added = Vec::new();
    for (role, scope) in &planned.adds {
        let operation = Operation::Add {
            role_id: role.id,
            scope: *scope,
        };
        let assignment_id = Uuid::new_v4();
        user_role_assignments::ActiveModel {
            id: Set(assignment_id),
            user_id: Set(user_id),
            role_id: Set(role.id),
            scope_department_id: Set(*scope),
            assigned_by: Set(actor_id),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&txn)
        .await
        .map_err(|e| {
            if e.to_string()
                .contains("duplicate key value violates unique constraint")
            {
                operation.failed(
                    AuthError::DbConflict,
                    RoleBatchFailureReason::ChangedMeanwhile,
                )
            } else {
                db_error("batch assignment insert")(e).into()
            }
        })?;
        record_required_auth_event(
            &txn,
            "auth.role_assigned",
            Some(actor_id),
            RoleAssignmentPayload {
                assignment_id,
                user_id,
                role_id: role.id,
                scope_department_id: *scope,
            },
        )
        .await?;
        added.push(UserRoleAssignmentDto {
            id: assignment_id,
            role_id: role.id,
            role_name: role.name.clone(),
            scope_department_id: *scope,
            assigned_by: actor_id,
            created_at: now,
        });
    }

    let super_admin_grants: Vec<Uuid> = planned
        .removes
        .iter()
        .filter(|(assignment, role)| {
            role.name == ROLE_SUPER_ADMIN && assignment.scope_department_id.is_none()
        })
        .map(|(assignment, _)| assignment.id)
        .collect();
    if let Some(&first) = super_admin_grants.first() {
        ensure_active_super_admin_remains(&txn, SuperAdminLoss::Assignments(&super_admin_grants))
            .await
            .map_err(|error| {
                let operation = Operation::Remove {
                    assignment_id: first,
                    role_id: planned
                        .removes
                        .iter()
                        .find(|(a, _)| a.id == first)
                        .map(|(_, r)| r.id),
                    scope: None,
                };
                operation.checked(error)
            })?;
    }
    for (assignment, role) in &planned.removes {
        let operation = Operation::Remove {
            assignment_id: assignment.id,
            role_id: Some(role.id),
            scope: assignment.scope_department_id,
        };
        let deleted = user_role_assignments::Entity::delete_many()
            .filter(user_role_assignments::Column::Id.eq(assignment.id))
            .filter(user_role_assignments::Column::UserId.eq(user_id))
            .exec(&txn)
            .await
            .map_err(db_error("batch assignment delete"))?;
        if deleted.rows_affected == 0 {
            return Err(operation.failed(
                AuthError::ResourceNotFound,
                RoleBatchFailureReason::AssignmentNotFound,
            ));
        }
        record_required_auth_event(
            &txn,
            "auth.role_unassigned",
            Some(actor_id),
            RoleAssignmentPayload {
                assignment_id: assignment.id,
                user_id,
                role_id: role.id,
                scope_department_id: assignment.scope_department_id,
            },
        )
        .await?;
    }

    let assignments = assignments_of(&txn, user_id).await?;
    if let Some(role_id) = scope_conflict(
        assignments
            .iter()
            .map(|assignment| (assignment.role_id, assignment.scope_department_id)),
        &planned,
    ) {
        return Err(conflict(
            &planned,
            role_id,
            RoleBatchFailureReason::ChangedMeanwhile,
        ));
    }
    txn.commit().await.map_err(db_error("batch commit"))?;
    let _ = AuthorizationService::new(db)
        .recompute_effective_permissions(user_id)
        .await;

    Ok(UserRoleAssignmentBatchResponse {
        assignments: visible_assignments(db, actor_id, assignments).await?,
        added,
        removed: planned.removes.iter().map(|(a, _)| a.id).collect(),
    })
}
