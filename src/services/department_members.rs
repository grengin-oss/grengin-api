// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use chrono::Utc;
use sea_orm::{
    ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, TransactionTrait,
    sea_query::{Expr, LockType},
};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    models::users::{self, UserStatus},
    services::{
        department_access::{DepartmentChangeDenial, deny_department_change, member_move_denial},
        role_assignment::{RoleChangeDenial, deny_user_management, user_management_denial},
    },
};

fn db_error(e: sea_orm::DbErr) -> AuthError {
    eprintln!("department members update error: {e}");
    AuthError::DbTimeout
}

enum MoveRefusal {
    Department(DepartmentChangeDenial),
    Member(Uuid, RoleChangeDenial),
}

pub async fn move_users_into_department(
    db: &DatabaseConnection,
    actor_id: Uuid,
    department_id: Uuid,
    user_ids: &[Uuid],
) -> Result<(), AuthError> {
    let txn = db.begin().await.map_err(db_error)?;
    let Some(refusal) = move_locked_users(&txn, actor_id, department_id, user_ids).await? else {
        return txn.commit().await.map_err(db_error);
    };
    // A refusal is logged after the transaction ends: inside it, the entry would be undone with it.
    txn.rollback().await.map_err(db_error)?;
    Err(match refusal {
        MoveRefusal::Department(denial) => {
            deny_department_change(db, actor_id, Some(department_id), denial).await
        }
        MoveRefusal::Member(user_id, denial) => {
            deny_user_management(db, actor_id, user_id, denial).await
        }
    })
}

// The users stay locked from the checks until the move commits. Otherwise someone another admin
// is moving elsewhere could pass as unassigned here and be pulled back out of that department.
// Everything here uses the transaction's own connection: asking the pool for another one while
// holding this one can leave every request waiting for the others.
async fn move_locked_users(
    txn: &DatabaseTransaction,
    actor_id: Uuid,
    department_id: Uuid,
    user_ids: &[Uuid],
) -> Result<Option<MoveRefusal>, AuthError> {
    let requested: HashSet<Uuid> = user_ids.iter().copied().collect();
    let locked: Vec<Uuid> = users::Entity::find()
        .select_only()
        .column(users::Column::Id)
        .filter(users::Column::Id.is_in(requested.iter().copied()))
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .order_by_asc(users::Column::Id)
        .lock(LockType::NoKeyUpdate)
        .into_tuple()
        .all(txn)
        .await
        .map_err(db_error)?;
    if locked.len() != requested.len() {
        return Err(AuthError::ResourceNotFound);
    }
    if let Some(denial) = member_move_denial(txn, actor_id, department_id, &locked).await? {
        return Ok(Some(MoveRefusal::Department(denial)));
    }
    for &user_id in &locked {
        if let Some(denial) = user_management_denial(txn, actor_id, user_id).await? {
            return Ok(Some(MoveRefusal::Member(user_id, denial)));
        }
    }
    users::Entity::update_many()
        .filter(users::Column::Id.is_in(locked))
        .col_expr(users::Column::DepartmentId, Expr::value(department_id))
        .col_expr(users::Column::UpdatedAt, Expr::value(Utc::now()))
        .exec(txn)
        .await
        .map_err(db_error)?;
    Ok(None)
}
