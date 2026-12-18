// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::Utc;
use sea_orm::{
    ActiveModelTrait,
    ActiveValue::Set,
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    IntoActiveModel, PaginatorTrait, QueryFilter, TransactionTrait,
    sea_query::{Expr, Func},
};
use uuid::Uuid;

use crate::{
    auth::{
        error::AuthError,
        permissions::{PERMISSION_DEPARTMENTS_MANAGE, PERMISSION_USERS_VIEW, ROLE_USER},
    },
    dto::admin_user::UserCreate,
    models::{
        roles, user_role_assignments,
        users::{self, TourGuideMetadata, UserStatus},
    },
    services::{
        authorization::{AuthorizationService, PermissionScopeMode},
        department_access::can_be_taken_in,
        role_assignment::{SuperAdminLoss, ensure_active_super_admin_remains},
        visible_departments::VisibleDepartments,
    },
};

fn db_error(context: &str) -> impl FnOnce(sea_orm::DbErr) -> AuthError + '_ {
    move |e| {
        eprintln!("{context}: {e}");
        AuthError::DbTimeout
    }
}

async fn begin(db: &DatabaseConnection) -> Result<DatabaseTransaction, AuthError> {
    db.begin().await.map_err(db_error("admin user transaction"))
}

async fn commit(txn: DatabaseTransaction) -> Result<(), AuthError> {
    txn.commit().await.map_err(db_error("admin user commit"))
}

// A department admin lists their own people plus, when they may add members, the unassigned users
// they could take in. Everyone else stays visible to org-wide viewers only.
pub async fn listable_users(
    db: &DatabaseConnection,
    actor_id: Uuid,
) -> Result<Condition, AuthError> {
    let visible = VisibleDepartments::load(db, actor_id, PERMISSION_USERS_VIEW, None).await?;
    let VisibleDepartments::Within(departments) = visible else {
        return Ok(Condition::all());
    };
    let mut listed = Condition::any().add(users::Column::DepartmentId.is_in(departments));
    if AuthorizationService::new(db)
        .user_has_permission(
            actor_id,
            PERMISSION_DEPARTMENTS_MANAGE,
            None,
            PermissionScopeMode::AllowAnyScope,
        )
        .await?
    {
        listed = listed.add(can_be_taken_in());
    }
    Ok(Condition::all()
        .add(users::Column::Status.ne(UserStatus::Deleted))
        .add(listed))
}

// Checking an email is free and writing it must not interleave with another such write. The API
// runs as one instance, so a process lock is enough; existing duplicates rule out a unique index.
static EMAIL_CLAIMS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn claim_email_writes() -> tokio::sync::MutexGuard<'static, ()> {
    EMAIL_CLAIMS.lock().await
}

// Sign-in picks the oldest account with an email, so a second one could never be used.
pub async fn ensure_email_free<C: ConnectionTrait>(
    db: &C,
    email: &str,
    except: Option<Uuid>,
) -> Result<(), AuthError> {
    let mut taken = users::Entity::find()
        .filter(
            Expr::expr(Func::lower(Expr::col(users::Column::Email)))
                .eq(Func::lower(Expr::val(email.trim()))),
        )
        .filter(users::Column::Status.ne(UserStatus::Deleted));
    if let Some(user_id) = except {
        taken = taken.filter(users::Column::Id.ne(user_id));
    }
    if taken
        .count(db)
        .await
        .map_err(db_error("email lookup error"))?
        > 0
    {
        return Err(AuthError::EmailAlreadyExist);
    }
    Ok(())
}

// The account and its role are one write: an account an admin was told failed must not stay
// behind, because a proxy sign-in with its email accepts it as an invitation.
pub async fn add_invited_user(
    db: &DatabaseConnection,
    actor_id: Uuid,
    req: UserCreate,
) -> Result<Uuid, AuthError> {
    let user_id = Uuid::new_v4();
    let now = Utc::now();
    let email = req.email.trim().to_string();
    let hd = email.split_once('@').map(|(_, domain)| domain.to_string());
    let user_email = email.clone();
    let user = users::ActiveModel {
        id: Set(user_id),
        status: Set(UserStatus::Active),
        picture: Set(None),
        email: Set(email),
        email_verified: Set(false),
        name: Set(Some(req.name)),
        password: Set(None),
        google_id: Set(None),
        azure_id: Set(None),
        mfa_enabled: Set(false),
        mfa_secret: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
        last_login_at: Set(now),
        password_changed_at: Set(None),
        hd: Set(hd),
        department_id: Set(req.department_id),
        is_independent: Set(false),
        effective_permissions: Set(None),
        metadata: Set(TourGuideMetadata::default().merge_into(None)),
        identities: Set(None),
    };
    let _claim = claim_email_writes().await;
    let txn = begin(db).await?;
    ensure_email_free(&txn, &user_email, None).await?;
    user.insert(&txn).await.map_err(db_error("insert error"))?;
    let role = roles::Entity::find()
        .filter(roles::Column::Name.eq(ROLE_USER))
        .one(&txn)
        .await
        .map_err(db_error("role lookup error"))?
        .ok_or(AuthError::ResourceNotFound)?;
    user_role_assignments::ActiveModel {
        id: Set(Uuid::new_v4()),
        user_id: Set(user_id),
        role_id: Set(role.id),
        scope_department_id: Set(None),
        assigned_by: Set(actor_id),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&txn)
    .await
    .map_err(db_error("role assignment insert error"))?;
    commit(txn).await?;
    Ok(user_id)
}

pub async fn set_user_status(
    db: &DatabaseConnection,
    user: users::Model,
    status: UserStatus,
) -> Result<(), AuthError> {
    let _claim = claim_email_writes().await;
    let txn = begin(db).await?;
    // Read again under the lock: the row may have been deleted or given another email meanwhile.
    let user = users::Entity::find_by_id(user.id)
        .one(&txn)
        .await
        .map_err(db_error("user lookup error"))?
        .ok_or(AuthError::EmailDoesNotExist)?;
    if status != UserStatus::Active {
        ensure_active_super_admin_remains(&txn, SuperAdminLoss::User(user.id)).await?;
    }
    if user.status == UserStatus::Deleted && status != UserStatus::Deleted {
        ensure_email_free(&txn, &user.email, Some(user.id)).await?;
    }
    let mut active = user.into_active_model();
    active.status = Set(status);
    active.updated_at = Set(Utc::now());
    active
        .update(&txn)
        .await
        .map_err(db_error("db update error"))?;
    commit(txn).await
}

pub async fn delete_user(db: &DatabaseConnection, user: users::Model) -> Result<(), AuthError> {
    set_user_status(db, user, UserStatus::Deleted).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::permissions::ROLE_SUPER_ADMIN;
    use crate::services::test_database::FreshDatabase;

    async fn user(db: &DatabaseConnection, email: &str) -> users::Model {
        users::Entity::find()
            .filter(users::Column::Email.eq(email))
            .one(db)
            .await
            .expect("user lookup")
            .expect("user row")
    }

    async fn make_super_admin(db: &DatabaseConnection, user_id: Uuid, actor_id: Uuid) -> Uuid {
        let role = roles::Entity::find()
            .filter(roles::Column::Name.eq(ROLE_SUPER_ADMIN))
            .one(db)
            .await
            .expect("role lookup")
            .expect("super admin role");
        let id = Uuid::new_v4();
        user_role_assignments::ActiveModel {
            id: Set(id),
            user_id: Set(user_id),
            role_id: Set(role.id),
            scope_department_id: Set(None),
            assigned_by: Set(actor_id),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
        }
        .insert(db)
        .await
        .expect("grant super admin");
        id
    }

    async fn super_admin_grant(db: &DatabaseConnection, user_id: Uuid) -> Uuid {
        let role = roles::Entity::find()
            .filter(roles::Column::Name.eq(ROLE_SUPER_ADMIN))
            .one(db)
            .await
            .expect("role lookup")
            .expect("super admin role");
        user_role_assignments::Entity::find()
            .filter(user_role_assignments::Column::UserId.eq(user_id))
            .filter(user_role_assignments::Column::RoleId.eq(role.id))
            .one(db)
            .await
            .expect("grant lookup")
            .expect("owner grant")
            .id
    }

    async fn remove_grant(db: &DatabaseConnection, assignment_id: Uuid) -> Result<(), AuthError> {
        let txn = begin(db).await?;
        ensure_active_super_admin_remains(&txn, SuperAdminLoss::Assignment(assignment_id)).await?;
        user_role_assignments::Entity::delete_by_id(assignment_id)
            .exec(&txn)
            .await
            .expect("delete grant");
        commit(txn).await
    }

    async fn bootstrap_owner(db: &DatabaseConnection) -> users::Model {
        crate::services::owner_bootstrap::ensure_bootstrap_super_admin(
            db,
            Some("owner@example.com"),
        )
        .await
        .expect("bootstrap owner");
        user(db, "owner@example.com").await
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn the_sole_owner_cannot_be_deleted_or_deactivated() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let owner = bootstrap_owner(db).await;

        for status in [UserStatus::Deactivated, UserStatus::Suspended] {
            assert!(matches!(
                set_user_status(db, owner.clone(), status).await,
                Err(AuthError::LastActiveSuperAdmin)
            ));
        }
        assert!(matches!(
            delete_user(db, owner.clone()).await,
            Err(AuthError::LastActiveSuperAdmin)
        ));
        assert_eq!(
            user(db, "owner@example.com").await.status,
            UserStatus::Active
        );

        let deputy = add_invited_user(
            db,
            owner.id,
            UserCreate {
                email: "deputy@example.com".into(),
                name: "Deputy".into(),
                department_id: None,
            },
        )
        .await
        .expect("add deputy");
        make_super_admin(db, deputy, owner.id).await;
        delete_user(db, owner.clone())
            .await
            .expect("another active super admin remains");
        assert_eq!(
            user(db, "owner@example.com").await.status,
            UserStatus::Deleted
        );
        fresh.remove().await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn the_sole_owner_cannot_lose_their_last_super_admin_grant() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let owner = bootstrap_owner(db).await;
        let grant = super_admin_grant(db, owner.id).await;

        assert!(matches!(
            remove_grant(db, grant).await,
            Err(AuthError::LastActiveSuperAdmin)
        ));
        assert!(
            user_role_assignments::Entity::find_by_id(grant)
                .one(db)
                .await
                .expect("grant lookup")
                .is_some()
        );

        let deputy = add_invited_user(
            db,
            owner.id,
            UserCreate {
                email: "deputy@example.com".into(),
                name: "Deputy".into(),
                department_id: None,
            },
        )
        .await
        .expect("add deputy");
        let deputy_grant = make_super_admin(db, deputy, owner.id).await;
        set_user_status(
            db,
            user(db, "deputy@example.com").await,
            UserStatus::Suspended,
        )
        .await
        .expect("the owner is still active");
        assert!(
            matches!(
                remove_grant(db, grant).await,
                Err(AuthError::LastActiveSuperAdmin)
            ),
            "a suspended super admin doesn't count"
        );
        set_user_status(db, user(db, "deputy@example.com").await, UserStatus::Active)
            .await
            .expect("reactivate deputy");
        remove_grant(db, grant)
            .await
            .expect("the deputy is an active super admin");
        assert!(matches!(
            remove_grant(db, deputy_grant).await,
            Err(AuthError::LastActiveSuperAdmin)
        ));
        fresh.remove().await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn an_added_user_gets_the_user_role_in_the_same_write() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let owner = bootstrap_owner(db).await;
        let request = || UserCreate {
            email: " ada@example.com ".into(),
            name: "Ada".into(),
            department_id: None,
        };
        let ada = add_invited_user(db, owner.id, request())
            .await
            .expect("add ada");
        let roles = crate::services::authorization::AuthorizationService::new(db)
            .user_roles_map(&[ada])
            .await
            .expect("roles")
            .remove(&ada)
            .unwrap_or_default();
        assert_eq!(roles, vec![ROLE_USER.to_string()]);
        assert_eq!(
            user(db, "ada@example.com").await.hd.as_deref(),
            Some("example.com")
        );

        roles::Entity::update_many()
            .col_expr(
                roles::Column::Name,
                sea_orm::sea_query::Expr::value("User (renamed)"),
            )
            .filter(roles::Column::Name.eq(ROLE_USER))
            .exec(db)
            .await
            .expect("hide the user role");
        let request = UserCreate {
            email: "grace@example.com".into(),
            ..request()
        };
        assert!(add_invited_user(db, owner.id, request).await.is_err());
        assert!(
            users::Entity::find()
                .filter(users::Column::Email.eq("grace@example.com"))
                .one(db)
                .await
                .expect("grace lookup")
                .is_none(),
            "a failed add leaves no invitation behind"
        );
        fresh.remove().await;
    }
}
