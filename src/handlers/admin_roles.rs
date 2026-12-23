// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use axum::{
    Json,
    extract::{Path, State},
};
use chrono::Utc;
use reqwest::StatusCode;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, JoinType, QueryFilter, QuerySelect, RelationTrait,
    Set, TransactionTrait,
};
use uuid::Uuid;

use crate::{
    auth::{
        claims::Claims,
        error::{AuthError, Error},
        permissions::{
            PERMISSION_ROLES_ASSIGN, PERMISSION_ROLES_MANAGE, PERMISSION_ROLES_VIEW,
            ROLE_DEPARTMENT_ADMIN, ROLE_SUPER_ADMIN,
        },
    },
    dto::admin_roles::{
        PermissionDto, PermissionsResponse, RoleAssignmentPayload, RoleBatchError,
        RoleCreatedPayload, RoleDto, RolePermissionRow, RoleRequest, RoleUpdateRequest,
        RoleUserCountRow, RolesResponse, UserRoleAssignmentBatchRequest,
        UserRoleAssignmentBatchResponse, UserRoleAssignmentDto, UserRoleAssignmentInput,
        UserRoleAssignmentsResponse,
    },
    models::{permissions, role_permissions, roles, user_role_assignments},
    services::{
        auth_audit::record_required_auth_event,
        authorization::{AuthorizationService, PermissionScopeMode},
        role_assignment::{
            SuperAdminLoss, changed_permissions, ensure_active_super_admin_remains,
            ensure_role_assignment_allowed, ensure_role_definition_allowed,
            ensure_role_grant_allowed, ensure_role_holder_change_allowed,
            ensure_user_management_allowed, resolve_permission_ids,
        },
        role_assignment_batch::{RoleBatchFailure, apply_role_batch},
        role_definitions,
    },
    state::SharedState,
};

#[utoipa::path(
    get,
    path = "/admin/permissions",
    summary = "List available permissions",
    tag = "admin",
    responses(
        (status = 200, body = PermissionsResponse),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn get_permissions(
    claims: Claims,
    State(app_state): State<SharedState>,
) -> Result<(StatusCode, Json<PermissionsResponse>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_VIEW,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;

    let permissions_list = permissions::Entity::find()
        .all(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("permissions lookup error: {e}");
            AuthError::DbTimeout
        })?;

    let permissions = permissions_list
        .into_iter()
        .map(|perm| PermissionDto {
            id: perm.id,
            domain: perm.domain,
            action: perm.action,
            is_scopeable: perm.is_scopeable,
            description_key: perm.description_key,
        })
        .collect();

    Ok((StatusCode::OK, Json(PermissionsResponse { permissions })))
}

#[utoipa::path(
    get,
    path = "/admin/roles",
    summary = "List roles",
    tag = "admin",
    responses(
        (status = 200, body = RolesResponse),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn list_roles(
    claims: Claims,
    State(app_state): State<SharedState>,
) -> Result<(StatusCode, Json<RolesResponse>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_VIEW,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;

    let roles_list = roles::Entity::find()
        .all(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("roles lookup error: {e}");
            AuthError::DbTimeout
        })?;

    let role_permissions_rows = role_permissions::Entity::find()
        .select_only()
        .column(role_permissions::Column::RoleId)
        .column_as(permissions::Column::Domain, "domain")
        .column_as(permissions::Column::Action, "action")
        .join(
            JoinType::InnerJoin,
            role_permissions::Relation::Permissions.def(),
        )
        .into_model::<RolePermissionRow>()
        .all(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role permissions lookup error: {e}");
            AuthError::DbTimeout
        })?;

    let mut permission_map: std::collections::HashMap<Uuid, Vec<String>> =
        std::collections::HashMap::new();
    for row in role_permissions_rows {
        permission_map
            .entry(row.role_id)
            .or_default()
            .push(format!("{}:{}", row.domain, row.action));
    }

    let role_user_counts = user_role_assignments::Entity::find()
        .select_only()
        .column_as(user_role_assignments::Column::RoleId, "role_id")
        .column_as(
            Expr::col(user_role_assignments::Column::UserId).count_distinct(),
            "user_count",
        )
        .group_by(user_role_assignments::Column::RoleId)
        .into_model::<RoleUserCountRow>()
        .all(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role user count lookup error: {e}");
            AuthError::DbTimeout
        })?;
    let role_user_count_map: std::collections::HashMap<Uuid, u64> = role_user_counts
        .into_iter()
        .map(|row| (row.role_id, row.user_count.max(0) as u64))
        .collect();

    let roles_response = roles_list
        .into_iter()
        .map(|role| RoleDto {
            id: role.id,
            name: role.name,
            is_system: role.is_system,
            permissions: permission_map.remove(&role.id).unwrap_or_default(),
            user_count: role_user_count_map.get(&role.id).copied().unwrap_or(0),
        })
        .collect();

    Ok((
        StatusCode::OK,
        Json(RolesResponse {
            roles: roles_response,
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/admin/roles",
    summary = "Create a role",
    tag = "admin",
    request_body = RoleRequest,
    responses(
        (status = 201, body = RoleDto),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 409, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn create_role(
    claims: Claims,
    State(app_state): State<SharedState>,
    Json(req): Json<RoleRequest>,
) -> Result<(StatusCode, Json<RoleDto>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_MANAGE,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;

    if roles::Entity::find()
        .filter(roles::Column::Name.eq(req.name.clone()))
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role lookup error: {e}");
            AuthError::DbTimeout
        })?
        .is_some()
    {
        return Err(AuthError::DbConflict);
    }

    ensure_role_definition_allowed(
        &app_state.database,
        claims.user_id,
        None,
        &changed_permissions(&[], &req.permissions),
    )
    .await?;

    let resolved = resolve_permission_ids(&app_state.database, &req.permissions).await?;

    let role_id = Uuid::new_v4();
    let now = Utc::now();
    let role_model = roles::ActiveModel {
        id: Set(role_id),
        name: Set(req.name.clone()),
        is_system: Set(false),
        created_at: Set(now),
        updated_at: Set(now),
    };

    let txn = app_state.database.begin().await.map_err(|e| {
        eprintln!("role create transaction error: {e}");
        AuthError::DbTimeout
    })?;
    role_model.insert(&txn).await.map_err(|e| {
        eprintln!("role insert error: {e}");
        AuthError::DbTimeout
    })?;

    let (assigned_permissions, permission_ids): (Vec<String>, Vec<Uuid>) =
        resolved.into_iter().unzip();

    if !permission_ids.is_empty() {
        let inserts: Vec<role_permissions::ActiveModel> = permission_ids
            .iter()
            .map(|permission_id| role_permissions::ActiveModel {
                role_id: Set(role_id),
                permission_id: Set(*permission_id),
            })
            .collect();

        role_permissions::Entity::insert_many(inserts)
            .exec(&txn)
            .await
            .map_err(|e| {
                eprintln!("role permissions insert error: {e}");
                AuthError::DbTimeout
            })?;
    }
    record_required_auth_event(
        &txn,
        "auth.role_created",
        Some(claims.user_id),
        RoleCreatedPayload {
            role_id,
            name: req.name.clone(),
            permissions: assigned_permissions.clone(),
        },
    )
    .await?;
    txn.commit().await.map_err(|e| {
        eprintln!("role create commit error: {e}");
        AuthError::DbTimeout
    })?;

    Ok((
        StatusCode::CREATED,
        Json(RoleDto {
            id: role_id,
            name: req.name,
            is_system: false,
            permissions: assigned_permissions,
            user_count: 0,
        }),
    ))
}

#[utoipa::path(
    get,
    path = "/admin/roles/{role_id}",
    summary = "Get a role",
    tag = "admin",
    params(
        ("role_id" = Uuid, Path, description = "Role id")
    ),
    responses(
        (status = 200, body = RoleDto),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 404, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn get_role_by_id(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(role_id): Path<Uuid>,
) -> Result<(StatusCode, Json<RoleDto>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_VIEW,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;

    let role = roles::Entity::find_by_id(role_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role lookup error: {e}");
            AuthError::DbTimeout
        })?
        .ok_or(AuthError::ResourceNotFound)?;

    let permission_rows = role_permissions::Entity::find()
        .select_only()
        .column(role_permissions::Column::RoleId)
        .column_as(permissions::Column::Domain, "domain")
        .column_as(permissions::Column::Action, "action")
        .join(
            JoinType::InnerJoin,
            role_permissions::Relation::Permissions.def(),
        )
        .filter(role_permissions::Column::RoleId.eq(role_id))
        .into_model::<RolePermissionRow>()
        .all(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role permissions lookup error: {e}");
            AuthError::DbTimeout
        })?;

    let permissions = permission_rows
        .into_iter()
        .map(|row| format!("{}:{}", row.domain, row.action))
        .collect();
    let user_count = user_role_assignments::Entity::find()
        .select_only()
        .column_as(
            Expr::col(user_role_assignments::Column::UserId).count_distinct(),
            "user_count",
        )
        .filter(user_role_assignments::Column::RoleId.eq(role_id))
        .into_tuple::<i64>()
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role assignment count error: {e}");
            AuthError::DbTimeout
        })?
        .unwrap_or(0)
        .max(0) as u64;

    Ok((
        StatusCode::OK,
        Json(RoleDto {
            id: role.id,
            name: role.name,
            is_system: role.is_system,
            permissions,
            user_count,
        }),
    ))
}

#[utoipa::path(
    put,
    path = "/admin/roles/{role_id}",
    summary = "Update a role",
    tag = "admin",
    request_body = RoleUpdateRequest,
    params(
        ("role_id" = Uuid, Path, description = "Role id")
    ),
    responses(
        (status = 200, body = RoleDto),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 404, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn update_role(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(role_id): Path<Uuid>,
    Json(req): Json<RoleUpdateRequest>,
) -> Result<(StatusCode, Json<RoleDto>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_MANAGE,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;

    let role =
        role_definitions::update_role(&app_state.database, claims.user_id, role_id, req).await?;
    Ok((StatusCode::OK, Json(role)))
}

#[utoipa::path(
    delete,
    path = "/admin/roles/{role_id}",
    summary = "Delete a role",
    tag = "admin",
    params(
        ("role_id" = Uuid, Path, description = "Role id")
    ),
    responses(
        (status = 204),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 404, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn delete_role(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(role_id): Path<Uuid>,
) -> Result<StatusCode, AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_MANAGE,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;

    role_definitions::delete_role(&app_state.database, claims.user_id, role_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/admin/users/{user_id}/roles",
    summary = "List a user's role assignments",
    tag = "admin",
    params(
        ("user_id" = Uuid, Path, description = "User id")
    ),
    responses(
        (status = 200, body = UserRoleAssignmentsResponse),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 404, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn list_user_role_assignments(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(user_id): Path<Uuid>,
) -> Result<(StatusCode, Json<UserRoleAssignmentsResponse>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_VIEW,
            None,
            PermissionScopeMode::RequireOrgWide,
            Some(user_id),
        )
        .await?;

    let assignments = user_role_assignments::Entity::find()
        .filter(user_role_assignments::Column::UserId.eq(user_id))
        .all(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role assignment lookup error: {e}");
            AuthError::DbTimeout
        })?;

    let role_map: std::collections::HashMap<Uuid, String> = roles::Entity::find()
        .select_only()
        .column(roles::Column::Id)
        .column(roles::Column::Name)
        .into_tuple::<(Uuid, String)>()
        .all(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("roles lookup error: {e}");
            AuthError::DbTimeout
        })?
        .into_iter()
        .collect();

    let assignments_response = assignments
        .into_iter()
        .map(|assignment| UserRoleAssignmentDto {
            id: assignment.id,
            role_id: assignment.role_id,
            role_name: role_map
                .get(&assignment.role_id)
                .cloned()
                .unwrap_or_default(),
            scope_department_id: assignment.scope_department_id,
            assigned_by: assignment.assigned_by,
            created_at: assignment.created_at,
        })
        .collect();

    Ok((
        StatusCode::OK,
        Json(UserRoleAssignmentsResponse {
            assignments: assignments_response,
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/admin/users/{user_id}/roles",
    summary = "Assign a role to a user",
    tag = "admin",
    request_body = UserRoleAssignmentInput,
    params(
        ("user_id" = Uuid, Path, description = "User id")
    ),
    responses(
        (status = 201, body = UserRoleAssignmentDto),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 404, content_type = "application/json", body = Error),
        (status = 409, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn assign_role_to_user(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(user_id): Path<Uuid>,
    Json(req): Json<UserRoleAssignmentInput>,
) -> Result<(StatusCode, Json<UserRoleAssignmentDto>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_ASSIGN,
            None,
            PermissionScopeMode::AllowAnyScope,
            None,
        )
        .await?;

    let role = roles::Entity::find_by_id(req.role_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role lookup error: {e}");
            AuthError::DbTimeout
        })?
        .ok_or(AuthError::ResourceNotFound)?;

    if role.name == ROLE_DEPARTMENT_ADMIN && req.scope_department_id.is_none() {
        return Err(AuthError::DbConflict);
    }

    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_ASSIGN,
            req.scope_department_id,
            PermissionScopeMode::RequireOrgWide,
            Some(user_id),
        )
        .await?;

    ensure_role_grant_allowed(
        &app_state.database,
        claims.user_id,
        &role,
        req.scope_department_id,
        &[user_id],
    )
    .await?;

    ensure_role_holder_change_allowed(
        &app_state.database,
        claims.user_id,
        &role,
        req.scope_department_id,
        user_id,
    )
    .await?;

    let assignment_id = Uuid::new_v4();
    let now = Utc::now();
    let assignment = user_role_assignments::ActiveModel {
        id: Set(assignment_id),
        user_id: Set(user_id),
        role_id: Set(req.role_id),
        scope_department_id: Set(req.scope_department_id),
        assigned_by: Set(claims.user_id),
        created_at: Set(now),
        updated_at: Set(now),
    };

    let txn = app_state.database.begin().await.map_err(|e| {
        eprintln!("role assignment transaction error: {e}");
        AuthError::DbTimeout
    })?;
    assignment.insert(&txn).await.map_err(|e| {
        let s = e.to_string();
        if s.contains("duplicate key value violates unique constraint") {
            AuthError::DbConflict
        } else {
            eprintln!("role assignment insert error: {e}");
            AuthError::DbTimeout
        }
    })?;
    record_required_auth_event(
        &txn,
        "auth.role_assigned",
        Some(claims.user_id),
        RoleAssignmentPayload {
            assignment_id,
            user_id,
            role_id: req.role_id,
            scope_department_id: req.scope_department_id,
        },
    )
    .await?;
    txn.commit().await.map_err(|e| {
        eprintln!("role assignment commit error: {e}");
        AuthError::DbTimeout
    })?;

    let _ = authz.recompute_effective_permissions(user_id).await;

    Ok((
        StatusCode::CREATED,
        Json(UserRoleAssignmentDto {
            id: assignment_id,
            role_id: req.role_id,
            role_name: role.name,
            scope_department_id: req.scope_department_id,
            assigned_by: claims.user_id,
            created_at: now,
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/admin/users/{user_id}/roles/batch",
    tag = "admin",
    description = "Adds then removes role assignments in one transaction: either every change is applied or none is. \
        An add the user already holds is a no-op. A role is held either for all departments or for specific departments; \
        a batch that would leave a role it adds held both ways is refused with `scope_conflict`. \
        On failure `failed_operation` names the change that was refused. \
        A batch with no changes or more than 100 is refused with 400. \
        `assignments` lists every assignment for callers who can view or assign roles organisation-wide; \
        a department-scoped admin sees only the assignments in departments they can assign roles in.",
    request_body = UserRoleAssignmentBatchRequest,
    params(
        ("user_id" = Uuid, Path, description = "User id")
    ),
    responses(
        (status = 200, body = UserRoleAssignmentBatchResponse),
        (status = 400, content_type = "application/json", body = RoleBatchError),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = RoleBatchError),
        (status = 404, content_type = "application/json", body = RoleBatchError),
        (status = 409, content_type = "application/json", body = RoleBatchError),
        (status = 503, content_type = "application/json", body = RoleBatchError)
    )
)]
pub async fn apply_user_role_batch(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path(user_id): Path<Uuid>,
    Json(req): Json<UserRoleAssignmentBatchRequest>,
) -> Result<Json<UserRoleAssignmentBatchResponse>, RoleBatchFailure> {
    let batch = apply_role_batch(&app_state.database, claims.user_id, user_id, req).await?;
    Ok(Json(batch))
}

#[utoipa::path(
    delete,
    path = "/admin/users/{user_id}/roles/{assignment_id}",
    summary = "Remove a role assignment from a user",
    tag = "admin",
    params(
        ("user_id" = Uuid, Path, description = "User id"),
        ("assignment_id" = Uuid, Path, description = "Assignment id")
    ),
    responses(
        (status = 204),
        (status = 401, content_type = "application/json", body = Error),
        (status = 403, content_type = "application/json", body = Error),
        (status = 404, content_type = "application/json", body = Error),
        (status = 503, content_type = "application/json", body = Error)
    )
)]
pub async fn remove_role_from_user(
    claims: Claims,
    State(app_state): State<SharedState>,
    Path((user_id, assignment_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_ASSIGN,
            None,
            PermissionScopeMode::AllowAnyScope,
            None,
        )
        .await?;
    ensure_user_management_allowed(&app_state.database, claims.user_id, user_id).await?;

    let assignment = user_role_assignments::Entity::find_by_id(assignment_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("assignment lookup error: {e}");
            AuthError::DbTimeout
        })?
        .ok_or(AuthError::ResourceNotFound)?;

    if assignment.user_id != user_id {
        return Err(AuthError::ResourceNotFound);
    }

    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_ROLES_ASSIGN,
            assignment.scope_department_id,
            PermissionScopeMode::RequireOrgWide,
            Some(user_id),
        )
        .await?;

    let role = roles::Entity::find_by_id(assignment.role_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("role lookup error: {e}");
            AuthError::DbTimeout
        })?
        .ok_or(AuthError::ResourceNotFound)?;
    ensure_role_assignment_allowed(
        &app_state.database,
        claims.user_id,
        &role,
        assignment.scope_department_id,
        &[user_id],
    )
    .await?;
    ensure_role_holder_change_allowed(
        &app_state.database,
        claims.user_id,
        &role,
        assignment.scope_department_id,
        user_id,
    )
    .await?;

    let txn = app_state.database.begin().await.map_err(|e| {
        eprintln!("assignment delete transaction error: {e}");
        AuthError::DbTimeout
    })?;
    if role.name == ROLE_SUPER_ADMIN && assignment.scope_department_id.is_none() {
        ensure_active_super_admin_remains(&txn, SuperAdminLoss::Assignment(assignment_id)).await?;
    }
    user_role_assignments::Entity::delete_by_id(assignment_id)
        .exec(&txn)
        .await
        .map_err(|e| {
            eprintln!("assignment delete error: {e}");
            AuthError::DbTimeout
        })?;
    record_required_auth_event(
        &txn,
        "auth.role_unassigned",
        Some(claims.user_id),
        RoleAssignmentPayload {
            assignment_id,
            user_id,
            role_id: assignment.role_id,
            scope_department_id: assignment.scope_department_id,
        },
    )
    .await?;
    txn.commit().await.map_err(|e| {
        eprintln!("assignment delete commit error: {e}");
        AuthError::DbTimeout
    })?;

    let _ = authz.recompute_effective_permissions(user_id).await;

    Ok(StatusCode::NO_CONTENT)
}
