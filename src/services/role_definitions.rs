// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, QuerySelect, Set, TransactionTrait,
    sea_query::{Expr, LockType, OnConflict, Query},
};
use uuid::Uuid;

use crate::{
    auth::{
        error::AuthError,
        permissions::{PERMISSION_ROLES_MANAGE, ROLE_SUPER_ADMIN},
    },
    dto::admin_roles::{RoleDeletedPayload, RoleDto, RoleUpdateRequest, RoleUpdatedPayload},
    models::{permissions, role_permissions, roles, user_role_assignments},
    services::{
        auth_audit::record_required_auth_event,
        authorization::AuthorizationService,
        permission_grants::{DepartmentScope, PermissionGrants},
        role_assignment::{
            RoleChangeDenial, changed_permissions, check_role_definition, check_role_update,
            deny_role_change, load_role_permission_keys, resolve_permission_ids,
        },
    },
};

fn db_error(action: &str) -> impl Fn(sea_orm::DbErr) -> AuthError {
    move |e| {
        eprintln!("role {action} error: {e}");
        AuthError::DbTimeout
    }
}

// Either the finished change, or why the actor may not make it.
type Change<T> = Result<Result<T, RoleChangeDenial>, AuthError>;

// Super Admin always holds every permission, including one a later release adds and forgets to
// grant.
pub async fn give_super_admin_every_permission(db: &DatabaseConnection) -> Result<(), AuthError> {
    let txn = db.begin().await.map_err(db_error("sync transaction"))?;
    let Some(role) = roles::Entity::find()
        .filter(roles::Column::Name.eq(ROLE_SUPER_ADMIN))
        .filter(roles::Column::IsSystem.eq(true))
        .one(&txn)
        .await
        .map_err(db_error("super admin lookup"))?
    else {
        return Ok(());
    };
    let held = Query::select()
        .column(role_permissions::Column::PermissionId)
        .from(role_permissions::Entity)
        .and_where(role_permissions::Column::RoleId.eq(role.id))
        .to_owned();
    let missing = permissions::Entity::find()
        .select_only()
        .column(permissions::Column::Id)
        .filter(permissions::Column::Id.not_in_subquery(held))
        .into_tuple::<Uuid>()
        .all(&txn)
        .await
        .map_err(db_error("missing permissions lookup"))?;
    if missing.is_empty() {
        return Ok(());
    }
    let rows = missing
        .into_iter()
        .map(|permission_id| role_permissions::ActiveModel {
            role_id: Set(role.id),
            permission_id: Set(permission_id),
        });
    // Another instance starting at the same time may have added them first.
    role_permissions::Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([
                role_permissions::Column::RoleId,
                role_permissions::Column::PermissionId,
            ])
            .do_nothing()
            .to_owned(),
        )
        .exec_without_returning(&txn)
        .await
        .map_err(db_error("super admin permissions insert"))?;
    AuthorizationService::new(&txn)
        .clear_effective_permissions_for_role(role.id)
        .await?;
    txn.commit().await.map_err(db_error("commit"))
}

pub async fn update_role(
    db: &DatabaseConnection,
    actor_id: Uuid,
    role_id: Uuid,
    request: RoleUpdateRequest,
) -> Result<RoleDto, AuthError> {
    let txn = db.begin().await.map_err(db_error("update transaction"))?;
    let change = apply_update(&txn, actor_id, role_id, request).await?;
    let (role, permissions) = finish(db, txn, actor_id, role_id, change).await?;
    let user_count = user_role_assignments::Entity::find()
        .select_only()
        .column_as(
            Expr::col(user_role_assignments::Column::UserId).count_distinct(),
            "user_count",
        )
        .filter(user_role_assignments::Column::RoleId.eq(role_id))
        .into_tuple::<i64>()
        .one(db)
        .await
        .map_err(db_error("assignment count"))?
        .unwrap_or(0)
        .max(0) as u64;
    Ok(RoleDto {
        id: role.id,
        name: role.name,
        is_system: role.is_system,
        permissions,
        user_count,
    })
}

pub async fn delete_role(
    db: &DatabaseConnection,
    actor_id: Uuid,
    role_id: Uuid,
) -> Result<(), AuthError> {
    let txn = db.begin().await.map_err(db_error("delete transaction"))?;
    let change = apply_delete(&txn, actor_id, role_id).await?;
    let holders = finish(db, txn, actor_id, role_id, change).await?;
    let _ = AuthorizationService::new(db)
        .recompute_effective_permissions_for_users(&holders)
        .await;
    Ok(())
}

// A refusal is logged after the transaction ends: inside it, the entry would be undone with it.
async fn finish<T>(
    db: &DatabaseConnection,
    txn: DatabaseTransaction,
    actor_id: Uuid,
    role_id: Uuid,
    change: Result<T, RoleChangeDenial>,
) -> Result<T, AuthError> {
    match change {
        Ok(done) => {
            txn.commit().await.map_err(db_error("commit"))?;
            Ok(done)
        }
        Err(denial) => {
            txn.rollback().await.map_err(db_error("rollback"))?;
            Err(deny_role_change(db, actor_id, role_id, denial).await)
        }
    }
}

// The role stays locked from here until the change commits, and everything the decision rests on
// is read after that. Otherwise an edit could be checked against permissions that someone with
// more rights has just replaced, and then undo theirs.
async fn lock_role(
    txn: &DatabaseTransaction,
    role_id: Uuid,
    lock: LockType,
) -> Result<roles::Model, AuthError> {
    roles::Entity::find_by_id(role_id)
        .lock(lock)
        .one(txn)
        .await
        .map_err(db_error("lookup"))?
        .ok_or(AuthError::ResourceNotFound)
}

async fn load_editor(txn: &DatabaseTransaction, actor_id: Uuid) -> Change<PermissionGrants> {
    let editor = PermissionGrants::load(txn, actor_id).await?;
    Ok(
        if editor.holds(PERMISSION_ROLES_MANAGE, DepartmentScope::OrgWide) {
            Ok(editor)
        } else {
            Err(RoleChangeDenial::MissingRolePermissions(vec![
                PERMISSION_ROLES_MANAGE.to_string(),
            ]))
        },
    )
}

async fn apply_update(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    role_id: Uuid,
    request: RoleUpdateRequest,
) -> Change<(roles::Model, Vec<String>)> {
    let RoleUpdateRequest { name, permissions } = request;
    let role = lock_role(txn, role_id, LockType::NoKeyUpdate).await?;
    let editor = match load_editor(txn, actor_id).await? {
        Ok(editor) => editor,
        Err(denial) => return Ok(Err(denial)),
    };
    let existing = load_role_permission_keys(txn, role_id).await?;
    let changed = permissions
        .as_deref()
        .map(|requested| changed_permissions(&existing, requested))
        .unwrap_or_default();
    if let Err(denial) = check_role_update(&role, name.as_deref(), &changed)
        .and_then(|()| check_role_definition(&editor, &changed))
    {
        return Ok(Err(denial));
    }
    let saved = match permissions {
        None => existing,
        Some(requested) => replace_permissions(txn, role_id, &requested).await?,
    };
    let mut update: roles::ActiveModel = role.into();
    if let Some(name) = &name {
        update.name = Set(name.clone());
    }
    update.updated_at = Set(Utc::now());
    let role = update.update(txn).await.map_err(db_error("update"))?;
    record_required_auth_event(
        txn,
        "auth.role_updated",
        Some(actor_id),
        RoleUpdatedPayload {
            role_id,
            name,
            permissions: saved.clone(),
        },
    )
    .await?;
    Ok(Ok((role, saved)))
}

async fn replace_permissions(
    txn: &DatabaseTransaction,
    role_id: Uuid,
    requested: &[String],
) -> Result<Vec<String>, AuthError> {
    let (keys, ids): (Vec<String>, Vec<Uuid>) = resolve_permission_ids(txn, requested)
        .await?
        .into_iter()
        .unzip();
    role_permissions::Entity::delete_many()
        .filter(role_permissions::Column::RoleId.eq(role_id))
        .exec(txn)
        .await
        .map_err(db_error("permissions delete"))?;
    if !ids.is_empty() {
        let rows = ids
            .into_iter()
            .map(|permission_id| role_permissions::ActiveModel {
                role_id: Set(role_id),
                permission_id: Set(permission_id),
            });
        role_permissions::Entity::insert_many(rows)
            .exec(txn)
            .await
            .map_err(db_error("permissions insert"))?;
    }
    AuthorizationService::new(txn)
        .clear_effective_permissions_for_role(role_id)
        .await?;
    Ok(keys)
}

async fn apply_delete(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    role_id: Uuid,
) -> Change<Vec<Uuid>> {
    let role = lock_role(txn, role_id, LockType::Update).await?;
    if role.is_system {
        return Err(AuthError::PermissionDenied);
    }
    let editor = match load_editor(txn, actor_id).await? {
        Ok(editor) => editor,
        Err(denial) => return Ok(Err(denial)),
    };
    let existing = load_role_permission_keys(txn, role_id).await?;
    if let Err(denial) = check_role_definition(&editor, &existing) {
        return Ok(Err(denial));
    }
    let holders = user_role_assignments::Entity::find()
        .select_only()
        .column(user_role_assignments::Column::UserId)
        .filter(user_role_assignments::Column::RoleId.eq(role_id))
        .into_tuple::<Uuid>()
        .all(txn)
        .await
        .map_err(db_error("assignment lookup"))?;
    roles::Entity::delete_by_id(role_id)
        .exec(txn)
        .await
        .map_err(db_error("delete"))?;
    record_required_auth_event(
        txn,
        "auth.role_deleted",
        Some(actor_id),
        RoleDeletedPayload {
            role_id,
            name: role.name,
        },
    )
    .await?;
    Ok(Ok(holders))
}
