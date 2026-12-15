// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use chrono::Utc;
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    TransactionTrait,
    sea_query::{Expr, LockType},
};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    models::users::{self, UserStatus},
    services::department_access::{ensure_member_move_allowed, ensure_members_manageable},
};

fn db_error(e: sea_orm::DbErr) -> AuthError {
    eprintln!("department members update error: {e}");
    AuthError::DbTimeout
}

// The users stay locked from the checks until the move commits. Otherwise someone another admin
// is moving elsewhere could pass as unassigned here and be pulled back out of that department.
pub async fn move_users_into_department(
    db: &DatabaseConnection,
    actor_id: Uuid,
    department_id: Uuid,
    user_ids: &[Uuid],
) -> Result<(), AuthError> {
    let requested: HashSet<Uuid> = user_ids.iter().copied().collect();
    let txn = db.begin().await.map_err(db_error)?;
    let locked: Vec<Uuid> = users::Entity::find()
        .select_only()
        .column(users::Column::Id)
        .filter(users::Column::Id.is_in(requested.iter().copied()))
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .order_by_asc(users::Column::Id)
        .lock(LockType::NoKeyUpdate)
        .into_tuple()
        .all(&txn)
        .await
        .map_err(db_error)?;
    if locked.len() != requested.len() {
        return Err(AuthError::ResourceNotFound);
    }
    ensure_member_move_allowed(db, actor_id, department_id, &locked).await?;
    ensure_members_manageable(db, actor_id, &locked).await?;
    users::Entity::update_many()
        .filter(users::Column::Id.is_in(locked))
        .col_expr(users::Column::DepartmentId, Expr::value(department_id))
        .col_expr(users::Column::UpdatedAt, Expr::value(Utc::now()))
        .exec(&txn)
        .await
        .map_err(db_error)?;
    txn.commit().await.map_err(db_error)
}
