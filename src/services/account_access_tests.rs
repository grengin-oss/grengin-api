// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::Utc;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, EntityTrait};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::{analytics::DepartmentAnalyticsQuery, notifications::NotificationDto},
    models::{
        projects::{self, ProjectVisibility},
        roles,
        users::{self, UserStatus},
    },
    services::{
        analytics::get_department_analytics,
        chat_share_notifications::{Delivery, delivery},
        department_helpers::tests::security_test_settings,
        department_policies::{allowed_model_keys_for_user, validate_retention_days},
        mcp_access::build_access_context,
        notifications::NotificationEvent,
        project_helpers::{ensure_addable_member, search_addable_members},
        role_assignment::ensure_role_holder_change_allowed,
        test_database::FreshDatabase,
    },
    state::AppState,
};

struct Organization {
    fresh: FreshDatabase,
    owner: Uuid,
    hr: Uuid,
    member: Uuid,
    sales: Uuid,
    emea: Uuid,
}

impl Organization {
    async fn create() -> Self {
        let fresh = FreshDatabase::create().await;
        let [owner, hr, member, sales, emea, other] = std::array::from_fn(|_| Uuid::new_v4());
        let mut sql = format!(
            r#"INSERT INTO departments (id, name, description, path, depth, "parentId", "retentionDays", "createdAt", "updatedAt")
                 VALUES ('{sales}', 'Sales', '', 'sales', 0, NULL, 30, now(), now()),
                        ('{emea}', 'EMEA', '', 'sales.emea', 1, '{sales}', NULL, now(), now()),
                        ('{other}', 'Other', '', 'other', 0, NULL, NULL, now(), now());"#
        );
        for (id, name, role) in [
            (owner, "owner", "Super Admin"),
            (hr, "hr_admin", "HR Admin"),
            (member, "member", "User"),
        ] {
            sql.push_str(&format!(
                r#"INSERT INTO users (id, status, email, name, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES ('{id}', 'active', '{name}@example.invalid', '{name}', true, false, now(), now(), now());
                   INSERT INTO user_role_assignments (id, "userId", "roleId", "assignedBy", "createdAt", "updatedAt")
                     SELECT gen_random_uuid(), '{id}', id, '{id}', now(), now() FROM roles WHERE name IN ('User', '{role}');"#
            ));
        }
        fresh.db.execute_unprepared(&sql).await.expect("fixtures");
        Self {
            fresh,
            owner,
            hr,
            member,
            sales,
            emea,
        }
    }

    async fn custom_role(&self, name: &str) -> roles::Model {
        let id = Uuid::new_v4();
        self.fresh
            .db
            .execute_unprepared(&format!(
                r#"INSERT INTO roles (id, name, "isSystem", "createdAt", "updatedAt")
                     VALUES ('{id}', '{name}', false, now(), now());"#
            ))
            .await
            .expect("custom role");
        roles::Entity::find_by_id(id)
            .one(&self.fresh.db)
            .await
            .expect("role lookup")
            .expect("role row")
    }

    async fn set_status(&self, user: Uuid, status: UserStatus) {
        users::ActiveModel {
            id: Set(user),
            status: Set(status),
            ..Default::default()
        }
        .update(&self.fresh.db)
        .await
        .expect("status");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn only_connector_admins_hand_out_roles_that_connector_rules_use() {
    let org = Organization::create().await;
    let db = &org.fresh.db;
    let plain = org.custom_role("Plain").await;
    let by_id = org.custom_role("Named by id").await;
    let by_name = org.custom_role("Named by name").await;
    db.execute_unprepared(&format!(
        r#"INSERT INTO mcp_access_policies (id, "targetType", "accessType", permission, "roleId", "roleName", "inheritDepartments", "createdAt")
             VALUES (gen_random_uuid(), 'server', 'role', 'full', '{}', NULL, true, now()),
                    (gen_random_uuid(), 'server', 'role', 'denied', NULL, 'Named by name', true, now());"#,
        by_id.id
    ))
    .await
    .expect("connector rules");

    for target in [org.hr, org.member] {
        ensure_role_holder_change_allowed(db, org.hr, &plain, None, target)
            .await
            .expect("a role no connector rule uses");
        for role in [&by_id, &by_name] {
            assert!(
                matches!(
                    ensure_role_holder_change_allowed(db, org.hr, role, None, target).await,
                    Err(AuthError::PermissionDenied)
                ),
                "{} decides connector access",
                role.name
            );
            ensure_role_holder_change_allowed(db, org.owner, role, None, target)
                .await
                .expect("a super admin manages connectors");
        }
    }
    // Held for one department only, the same role opens no connector, so granting it that way
    // (as naming a department admin does) needs no connector rights.
    for role in [&by_id, &by_name] {
        ensure_role_holder_change_allowed(db, org.hr, role, Some(org.sales), org.member)
            .await
            .expect("a department-scoped role");
        db.execute_unprepared(&format!(
            r#"INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                 VALUES (gen_random_uuid(), '{}', '{}', '{}', '{}', now(), now())"#,
            org.member, role.id, org.sales, org.hr
        ))
        .await
        .expect("scoped role");
    }
    let context = build_access_context(db, org.member)
        .await
        .expect("connector access");
    for role in [&by_id, &by_name] {
        assert!(!context.role_ids.contains(&role.id) && !context.role_names.contains(&role.name));
    }
    assert!(
        matches!(
            ensure_role_holder_change_allowed(db, org.hr, &plain, None, org.owner).await,
            Err(AuthError::PermissionDenied)
        ),
        "an HR admin doesn't change a super admin's roles"
    );
    org.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn project_member_search_finds_only_active_people_by_the_text_typed() {
    let org = Organization::create().await;
    let db = &org.fresh.db;
    let now = Utc::now();
    let project = projects::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set("Project".into()),
        description: Set(None),
        category: Set("research".into()),
        visibility: Set(ProjectVisibility::Private),
        owner_id: Set(org.owner),
        instructions: Set(None),
        last_activity_at: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(db)
    .await
    .expect("project");
    let found = async |text: &str| {
        search_addable_members(db, &project, text, 50)
            .await
            .expect("search")
            .into_iter()
            .map(|user| user.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(found("MEMBER").await, vec![org.member]);
    assert!(found("%").await.is_empty(), "a wildcard is plain text");
    assert_eq!(found("_").await, vec![org.hr], "only hr_admin contains it");
    assert!(
        found("owner").await.is_empty(),
        "the owner is already in the project"
    );
    for status in [
        UserStatus::Pending,
        UserStatus::Suspended,
        UserStatus::Deactivated,
        UserStatus::Deleted,
    ] {
        ensure_addable_member(db, org.member)
            .await
            .expect("active member");
        org.set_status(org.member, status).await;
        assert!(found("member").await.is_empty());
        assert!(matches!(
            ensure_addable_member(db, org.member).await,
            Err(AuthError::ResourceNotFound)
        ));
        org.set_status(org.member, UserStatus::Active).await;
    }
    org.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_suspended_person_stops_receiving_notifications() {
    let org = Organization::create().await;
    let state = AppState::for_tests(
        org.fresh.db.clone(),
        security_test_settings("postgres://unused".into()),
    );
    let event = NotificationEvent {
        user_id: org.member,
        notification: NotificationDto {
            id: Uuid::new_v4(),
            department_id: None,
            kind: "budget.low".into(),
            title: String::new(),
            body: String::new(),
            payload: serde_json::json!({}),
            period_start: Utc::now(),
            created_at: Utc::now(),
            read_at: None,
        },
    };
    assert_eq!(delivery(&state, &event, org.member).await, Delivery::Send);
    assert_eq!(delivery(&state, &event, org.hr).await, Delivery::Skip);
    org.set_status(org.member, UserStatus::Suspended).await;
    assert_eq!(delivery(&state, &event, org.member).await, Delivery::Close);
    drop(state);
    org.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn department_limits_and_filters_follow_the_tree() {
    let org = Organization::create().await;
    let db = &org.fresh.db;
    assert!(
        validate_retention_days(db, Some(org.emea), Some(31))
            .await
            .is_err(),
        "EMEA sets no limit, so Sales' 30 days applies below it"
    );
    validate_retention_days(db, Some(org.emea), Some(30))
        .await
        .expect("within the limit");

    let names = async |department_id: Option<Uuid>| {
        let query = DepartmentAnalyticsQuery {
            start_date: None,
            end_date: None,
            offset: None,
            limit: None,
            search: None,
            live: None,
            department_id,
            sort: None,
            ascending: Some(true),
        };
        get_department_analytics(db, query)
            .await
            .expect("analytics")
            .departments
            .into_iter()
            .map(|row| row.department)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(None).await, ["EMEA", "Other", "Sales"]);
    assert_eq!(names(Some(org.sales)).await, ["EMEA", "Sales"]);
    assert!(names(Some(Uuid::new_v4())).await.is_empty());

    assert!(
        allowed_model_keys_for_user(db, org.member)
            .await
            .expect("no department")
            .is_none()
    );
    db.execute_unprepared("ALTER TABLE department_allowed_models RENAME TO unavailable")
        .await
        .expect("break the lookup");
    users::ActiveModel {
        id: Set(org.member),
        department_id: Set(Some(org.emea)),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("join EMEA");
    assert!(
        allowed_model_keys_for_user(db, org.member).await.is_err(),
        "a failed lookup must not read as no limit"
    );
    org.fresh.remove().await;
}
