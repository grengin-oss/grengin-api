// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use axum::{
    Json,
    extract::{Path, Query, State},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseConnection, DbBackend, EntityTrait, PaginatorTrait,
    QueryFilter, QuerySelect, Statement,
};
use uuid::Uuid;

use crate::{
    auth::{claims::Claims, error::AuthError},
    dto::{
        admin_department::{
            Department, DepartmentCreate, DepartmentListQuery, DepartmentModelKey, DepartmentMove,
            DepartmentTreeQuery, DepartmentUpdate,
        },
        admin_department_budget::DepartmentBudgetStatus,
    },
    handlers::{
        admin_department::{
            create_department, delete_department, get_departments_tree, list_departments,
            move_department, update_department,
        },
        admin_department_budgets::get_department_budget,
        me::{get_my_administered_departments_list, get_my_administered_departments_tree},
    },
    models::{
        auth_audit_events,
        departments::{self, ActionOnExceed, BudgetPeriod},
        users,
    },
    services::{department_helpers::tests::security_test_settings, test_database::FreshDatabase},
    state::{AppState, SharedState},
};

// Every handler here runs on a pool with one connection, so one that asks the pool for another
// while it holds its transaction fails.
struct Organization {
    fresh: FreshDatabase,
    pool: DatabaseConnection,
    state: SharedState,
    owner: Uuid,
    manager: Uuid,
    mover: Uuid,
    member: Uuid,
}

impl Organization {
    async fn create() -> Self {
        let fresh = FreshDatabase::create().await;
        let [owner, manager, mover, member, mover_role] = std::array::from_fn(|_| Uuid::new_v4());
        let mut sql = format!(
            r#"INSERT INTO roles (id, name, "isSystem", "createdAt", "updatedAt")
                 VALUES ('{mover_role}', 'Mover', false, now(), now());
               INSERT INTO role_permissions ("roleId", "permissionId")
                 SELECT '{mover_role}', id FROM permissions WHERE domain = 'departments';"#
        );
        for (id, name, role) in [
            (owner, "owner", "Super Admin"),
            (manager, "manager", "User"),
            (mover, "mover", "Mover"),
            (member, "member", "User"),
        ] {
            sql.push_str(&format!(
                r#"INSERT INTO users (id, status, email, name, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES ('{id}', 'active', '{name}@example.invalid', '{name}', true, false, now(), now(), now());
                   INSERT INTO user_role_assignments (id, "userId", "roleId", "assignedBy", "createdAt", "updatedAt")
                     SELECT gen_random_uuid(), '{id}', id, '{id}', now(), now() FROM roles WHERE name = '{role}';"#
            ));
        }
        fresh.db.execute_unprepared(&sql).await.expect("fixtures");
        let pool = fresh.single_connection().await;
        let state = AppState::for_tests(
            pool.clone(),
            security_test_settings("postgres://unused".into()),
        );
        Self {
            fresh,
            pool,
            state,
            owner,
            manager,
            mover,
            member,
        }
    }

    async fn remove(self) {
        drop(self.state);
        self.pool.close().await.expect("close the small pool");
        self.fresh.remove().await;
    }

    async fn add(
        &self,
        actor: Uuid,
        parent_id: Option<Uuid>,
        admin_ids: Vec<Uuid>,
    ) -> Result<Uuid, AuthError> {
        create_department(
            claims(actor),
            State(self.state.clone()),
            Json(DepartmentCreate {
                name: format!("Team {}", Uuid::new_v4().simple()),
                description: String::new(),
                parent_id,
                admin_ids: Some(admin_ids),
                retention_days: Some(30),
                allowed_models: Some(vec![small_model()]),
            }),
        )
        .await
        .map(|(_, Json(department))| department.id)
    }

    async fn update(
        &self,
        actor: Uuid,
        id: Uuid,
        req: DepartmentUpdate,
    ) -> Result<Department, AuthError> {
        update_department(
            claims(actor),
            State(self.state.clone()),
            Path(id),
            Json(req),
        )
        .await
        .map(|(_, Json(department))| department)
    }

    async fn fund(&self, id: Uuid, amount: f32, period: BudgetPeriod) {
        self.update(
            self.owner,
            id,
            DepartmentUpdate {
                budget_allocated: Some(amount),
                budget_period: Some(period),
                action_on_exceed: Some(ActionOnExceed::Block),
                ..no_change()
            },
        )
        .await
        .expect("fund the department");
    }

    // Uses the role with this name, which is created with these permissions if there are any.
    async fn person_with(&self, id: Uuid, role: &str, permissions: &[&str], scope: Option<Uuid>) {
        let mut sql = String::new();
        if !permissions.is_empty() {
            let keys = permissions.join("', '");
            sql.push_str(&format!(
                r#"INSERT INTO roles (id, name, "isSystem", "createdAt", "updatedAt")
                     VALUES (gen_random_uuid(), '{role}', false, now(), now());
                   INSERT INTO role_permissions ("roleId", "permissionId")
                     SELECT r.id, p.id FROM roles r, permissions p
                     WHERE r.name = '{role}' AND p.domain || ':' || p.action IN ('{keys}');"#
            ));
        }
        let scope = scope.map_or("NULL".to_string(), |scope| format!("'{scope}'"));
        sql.push_str(&format!(
            r#"INSERT INTO users (id, status, email, name, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{id}', 'active', '{id}@example.invalid', '{role}', true, false, now(), now(), now());
               INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                 SELECT gen_random_uuid(), '{id}', id, {scope}, '{id}', now(), now() FROM roles WHERE name = '{role}';"#
        ));
        self.fresh
            .db
            .execute_unprepared(&sql)
            .await
            .expect("person");
    }

    async fn stored(&self, id: Uuid) -> String {
        self.fresh
            .db
            .query_one(Statement::from_string(
                DbBackend::Postgres,
                format!("SELECT row_to_json(d)::text AS row FROM departments d WHERE id = '{id}'"),
            ))
            .await
            .expect("department")
            .expect("department row")
            .try_get("", "row")
            .expect("row")
    }

    async fn relocate(
        &self,
        actor: Uuid,
        id: Uuid,
        new_parent_id: Uuid,
    ) -> Result<Department, AuthError> {
        move_department(
            claims(actor),
            State(self.state.clone()),
            Path(id),
            Json(DepartmentMove { new_parent_id }),
        )
        .await
        .map(|(_, Json(department))| department)
    }

    async fn delete(&self, actor: Uuid, id: Uuid) -> Result<(), AuthError> {
        delete_department(claims(actor), State(self.state.clone()), Path(id))
            .await
            .map(|_| ())
    }

    async fn budget(&self, id: Uuid) -> DepartmentBudgetStatus {
        get_department_budget(claims(self.owner), State(self.state.clone()), Path(id))
            .await
            .expect("budget")
            .1
            .0
    }

    async fn put_in(&self, user: Uuid, department: Uuid) {
        self.run(&format!(
            r#"UPDATE users SET "departmentId" = '{department}' WHERE id = '{user}'"#
        ))
        .await;
    }

    async fn spend(&self, user: Uuid, department: Uuid, usd: i64) {
        self.put_in(user, department).await;
        self.run(&format!(
            r#"INSERT INTO usage_logs (id, identifier, "userId", "modelProvider", "modelName", "requestTokens", "responseTokens", "totalTokens", "costUsd", "latencyMs", "timestamp", status)
                 VALUES (gen_random_uuid(), 'x', '{user}', 'p', 'm', 0, 0, 0, {usd}, 0, now(), 'charged')"#
        ))
        .await;
    }

    async fn run(&self, sql: &str) {
        self.fresh.db.execute_unprepared(sql).await.expect(sql);
    }

    async fn department_of(&self, user: Uuid) -> Option<Uuid> {
        users::Entity::find_by_id(user)
            .select_only()
            .column(users::Column::DepartmentId)
            .into_tuple()
            .one(&self.fresh.db)
            .await
            .expect("user lookup")
            .expect("user row")
    }

    async fn departments(&self) -> u64 {
        departments::Entity::find()
            .count(&self.fresh.db)
            .await
            .expect("departments")
    }

    async fn refusals(&self, actor: Uuid) -> u64 {
        auth_audit_events::Entity::find()
            .filter(auth_audit_events::Column::Event.eq("auth.permission_denied"))
            .filter(auth_audit_events::Column::ActorId.eq(actor))
            .count(&self.fresh.db)
            .await
            .expect("audit events")
    }
}

fn claims(user_id: Uuid) -> Claims {
    Claims {
        sub: "department-changes".into(),
        name: None,
        user_id,
        exp: usize::MAX,
    }
}

fn small_model() -> DepartmentModelKey {
    DepartmentModelKey {
        provider: "openai".into(),
        model: "small".into(),
    }
}

fn no_change() -> DepartmentUpdate {
    DepartmentUpdate {
        name: None,
        description: None,
        parent_id: None,
        admin_ids: None,
        budget_allocated: None,
        budget_period: None,
        action_on_exceed: None,
        retention_days: None,
        allowed_models: None,
    }
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn department_changes_need_only_one_connection() {
    let org = Organization::create().await;
    let sales = org.add(org.owner, None, vec![org.manager]).await.unwrap();
    let support = org.add(org.owner, None, vec![]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Monthly).await;
    org.fund(support, 50.0, BudgetPeriod::Monthly).await;
    let team = org
        .add(org.owner, Some(sales), vec![org.manager])
        .await
        .expect("create under a limited parent");
    let updated = org
        .update(
            org.owner,
            team,
            DepartmentUpdate {
                name: Some("EMEA".into()),
                admin_ids: Some(vec![org.member]),
                budget_allocated: Some(20.0),
                retention_days: Some(10),
                allowed_models: Some(vec![small_model()]),
                ..no_change()
            },
        )
        .await
        .expect("update every checked field");
    assert_eq!(updated.name, "EMEA");
    assert_eq!(updated.admin_ids, vec![org.member]);
    assert_eq!(updated.retention_days, Some(10));

    let moved = org.relocate(org.owner, team, support).await.expect("move");
    assert_eq!(moved.parent_id, Some(support));
    let back = org
        .update(
            org.owner,
            team,
            DepartmentUpdate {
                parent_id: Some(sales),
                ..no_change()
            },
        )
        .await
        .expect("move back with PUT");
    assert_eq!(back.parent_id, Some(sales));
    assert!(back.path.starts_with(&updated.path), "{}", back.path);

    org.put_in(org.member, team).await;
    org.delete(org.manager, team)
        .await
        .expect("a department admin deletes a team of its own");
    assert_eq!(
        org.department_of(org.member).await,
        Some(sales),
        "its member joins the department above"
    );
    org.delete(org.owner, support).await.expect("delete");
    assert_eq!(org.departments().await, 1);
    org.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_refused_department_change_is_logged_and_changes_nothing() {
    let org = Organization::create().await;
    let denied = |result: Result<(), AuthError>| {
        assert!(
            matches!(result, Err(AuthError::PermissionDenied)),
            "{result:?}"
        );
    };
    let sales = org.add(org.owner, None, vec![org.manager]).await.unwrap();
    let support = org.add(org.owner, None, vec![]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Monthly).await;
    org.fund(support, 100.0, BudgetPeriod::Monthly).await;
    let team = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.fund(team, 20.0, BudgetPeriod::Monthly).await;
    org.put_in(org.owner, team).await;

    denied(
        org.update(
            org.manager,
            sales,
            DepartmentUpdate {
                name: Some("Renamed".into()),
                budget_allocated: Some(500.0),
                ..no_change()
            },
        )
        .await
        .map(|_| ()),
    );
    assert_eq!(org.refusals(org.manager).await, 1, "budget of a top team");

    denied(
        org.add(org.manager, Some(sales), vec![org.owner])
            .await
            .map(|_| ()),
    );
    assert_eq!(org.refusals(org.manager).await, 2, "admin out of reach");

    denied(org.delete(org.manager, team).await);
    assert_eq!(org.refusals(org.manager).await, 3, "a Super Admin inside");

    denied(org.relocate(org.mover, team, support).await.map(|_| ()));
    assert_eq!(org.refusals(org.mover).await, 1, "a budget moves along");

    assert_eq!(org.departments().await, 3);
    assert_eq!(org.department_of(org.owner).await, Some(team));
    let sales_row = departments::Entity::find_by_id(sales)
        .select_only()
        .column(departments::Column::Name)
        .column(departments::Column::BudgetAllocated)
        .into_tuple::<(String, rust_decimal::Decimal)>()
        .one(&org.fresh.db)
        .await
        .unwrap()
        .unwrap();
    assert!(sales_row.0.starts_with("Team"), "{}", sales_row.0);
    assert_eq!(sales_row.1, 100.into());
    let parent = departments::Entity::find_by_id(team)
        .select_only()
        .column(departments::Column::ParentId)
        .into_tuple::<Option<Uuid>>()
        .one(&org.fresh.db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parent, Some(sales));
    org.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn moving_a_department_away_cannot_reopen_a_used_up_budget() {
    let org = Organization::create().await;
    let sales = org.add(org.owner, None, vec![]).await.unwrap();
    let support = org.add(org.owner, None, vec![]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Yearly).await;
    org.fund(support, 200.0, BudgetPeriod::Yearly).await;
    let spent = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    let idle = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.fund(idle, 20.0, BudgetPeriod::Yearly).await;
    org.spend(org.manager, sales, 70).await;
    org.spend(org.member, spent, 30).await;

    let refused = |result: Result<Department, AuthError>| {
        assert!(
            matches!(result, Err(AuthError::MoveReopensBudget)),
            "{:?}",
            result.map(|department| department.parent_id)
        );
    };
    refused(org.relocate(org.owner, spent, support).await);
    let with_put = DepartmentUpdate {
        parent_id: Some(support),
        ..no_change()
    };
    refused(org.update(org.owner, spent, with_put).await);
    org.relocate(org.owner, idle, support)
        .await
        .expect("it spent nothing, so no spending leaves with it");
    assert!(
        matches!(
            org.relocate(org.owner, idle, sales).await,
            Err(AuthError::BudgetExceedsParentAvailable)
        ),
        "Sales has nothing left to give it"
    );
    org.fund(sales, 101.0, BudgetPeriod::Yearly).await;
    let moved = org
        .relocate(org.owner, spent, support)
        .await
        .expect("the budget was raised first");
    assert_eq!(moved.parent_id, Some(support));
    org.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn taking_spending_out_of_a_budget_needs_the_right_to_raise_it() {
    let org = Organization::create().await;
    let sales = org.add(org.owner, None, vec![org.manager]).await.unwrap();
    let support = org.add(org.owner, None, vec![]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Yearly).await;
    let spent = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    let idle = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.spend(org.manager, sales, 60).await;
    org.spend(org.member, spent, 30).await;

    let to_support = DepartmentUpdate {
        parent_id: Some(support),
        ..no_change()
    };
    for result in [
        org.relocate(org.mover, spent, support).await,
        org.update(org.mover, spent, to_support).await,
    ] {
        assert!(matches!(result, Err(AuthError::PermissionDenied)));
    }
    assert_eq!(org.refusals(org.mover).await, 2, "both refusals are logged");
    assert_eq!(org.budget(sales).await.budget_used, 90.0);

    org.relocate(org.mover, idle, support)
        .await
        .expect("a department that spent nothing");
    let inner = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.relocate(org.manager, spent, inner)
        .await
        .expect("a move inside the same budget");
    org.relocate(org.owner, spent, support)
        .await
        .expect("someone who may raise the budget");
    assert_eq!(org.budget(sales).await.budget_used, 60.0);

    org.relocate(org.owner, spent, sales).await.expect("back");
    org.update(
        org.owner,
        sales,
        DepartmentUpdate {
            action_on_exceed: Some(ActionOnExceed::Warn),
            ..no_change()
        },
    )
    .await
    .expect("only warn");
    org.relocate(org.mover, spent, support)
        .await
        .expect("a budget that only warns has no limit to protect");
    org.remove().await;
}

// Sales has 100, of which 40 is reserved for EMEA. The shared 60 is used up: 30 by Sales and 30 by
// a team without a budget. Moving that team under EMEA makes EMEA's reserve pay for it.
#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_funded_teams_reserve_cannot_quietly_pay_for_shared_spending() {
    let org = Organization::create().await;
    let sales = org.add(org.owner, None, vec![org.manager]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Yearly).await;
    let emea = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.fund(emea, 40.0, BudgetPeriod::Yearly).await;
    let team = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.spend(org.manager, sales, 30).await;
    org.spend(org.member, team, 30).await;
    let to_emea = || DepartmentUpdate {
        parent_id: Some(emea),
        ..no_change()
    };

    for result in [
        org.relocate(org.mover, team, emea).await,
        org.update(org.mover, team, to_emea()).await,
    ] {
        assert!(matches!(result, Err(AuthError::PermissionDenied)));
    }
    assert_eq!(org.refusals(org.mover).await, 2);
    for result in [
        org.relocate(org.manager, team, emea).await,
        org.update(org.manager, team, to_emea()).await,
        org.relocate(org.owner, team, emea).await,
    ] {
        assert!(
            matches!(result, Err(AuthError::MoveReopensBudget)),
            "the shared part is used up"
        );
    }
    assert_eq!(org.budget(sales).await.budget_used, 60.0);

    org.fund(sales, 110.0, BudgetPeriod::Yearly).await;
    assert!(matches!(
        org.relocate(org.mover, team, emea).await,
        Err(AuthError::PermissionDenied)
    ));
    org.relocate(org.manager, team, emea)
        .await
        .expect("a department admin divides the budget of its own department");
    let budget = org.budget(sales).await;
    assert_eq!((budget.budget_used, budget.budget_available), (30.0, 40.0));
    org.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_reserved_share_returns_only_with_budget_rights_over_the_old_parent() {
    let org = Organization::create().await;
    let sales = org.add(org.owner, None, vec![]).await.unwrap();
    let support = org.add(org.owner, None, vec![org.mover]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Yearly).await;
    org.fund(support, 100.0, BudgetPeriod::Yearly).await;
    let team = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.fund(team, 40.0, BudgetPeriod::Yearly).await;
    for result in [
        org.relocate(org.mover, team, support).await,
        org.update(
            org.mover,
            team,
            DepartmentUpdate {
                parent_id: Some(support),
                ..no_change()
            },
        )
        .await,
    ] {
        assert!(matches!(result, Err(AuthError::PermissionDenied)));
    }
    assert_eq!(org.budget(sales).await.budget_distributed, 40.0);
    org.relocate(org.owner, team, support)
        .await
        .expect("budget rights over both parents");
    org.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_sub_departments_spending_covers_the_period_of_the_budget_it_spends() {
    let org = Organization::create().await;
    let sales = org.add(org.owner, None, vec![]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Daily).await;
    let funded = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.fund(funded, 20.0, BudgetPeriod::Yearly).await;
    let sharing = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.fund(sharing, 0.0, BudgetPeriod::Yearly).await;
    for (user, department, spent_at) in [
        (
            org.member,
            funded,
            "date_trunc('year', now() AT TIME ZONE 'utc')",
        ),
        (org.manager, sharing, "now() - interval '2 days'"),
    ] {
        org.put_in(user, department).await;
        org.run(&format!(
            r#"INSERT INTO usage_logs (id, identifier, "userId", "modelProvider", "modelName", "requestTokens", "responseTokens", "totalTokens", "costUsd", "latencyMs", "timestamp", status)
                 VALUES (gen_random_uuid(), 'x', '{user}', 'p', 'm', 0, 0, 0, 15, 0, {spent_at}, 'charged')"#
        ))
        .await;
    }
    let budget = org.budget(sales).await;
    let used = |id| {
        budget
            .sub_department_budgets
            .iter()
            .find(|child| child.department_id == id)
            .expect("sub-department")
            .used
    };
    assert_eq!(used(funded), 15.0, "its own yearly budget");
    assert_eq!(used(sharing), 0.0, "it spends the daily budget of Sales");
    org.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn deleting_a_funded_team_needs_the_right_to_change_its_budget() {
    let org = Organization::create().await;
    let sales = org.add(org.owner, None, vec![]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Yearly).await;
    let team = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.fund(team, 40.0, BudgetPeriod::Yearly).await;
    let idle = org.add(org.owner, Some(sales), vec![]).await.unwrap();

    for id in [team, sales] {
        assert!(matches!(
            org.delete(org.mover, id).await,
            Err(AuthError::PermissionDenied)
        ));
    }
    assert_eq!(org.refusals(org.mover).await, 2);
    assert_eq!(org.departments().await, 3);
    org.delete(org.mover, idle)
        .await
        .expect("a team without a budget");
    org.delete(org.owner, team)
        .await
        .expect("someone who may change the budget");
    assert_eq!(org.budget(sales).await.budget_distributed, 0.0);
    org.remove().await;
}

// Sales has 100: 50 reserved for APAC, which spent nothing, and a shared 50 that Sales (10) and a
// team without a budget (40) used up. Funding that team with 1 leaves it 39 over its share, which
// still comes out of Sales: APAC's unspent reserve doesn't cover it.
#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn funding_a_team_cannot_reopen_its_parents_used_up_share() {
    let org = Organization::create().await;
    let sales = org.add(org.owner, None, vec![]).await.unwrap();
    org.fund(sales, 100.0, BudgetPeriod::Yearly).await;
    let apac = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.fund(apac, 50.0, BudgetPeriod::Yearly).await;
    let team = org.add(org.owner, Some(sales), vec![]).await.unwrap();
    org.spend(org.manager, sales, 10).await;
    org.spend(org.member, team, 40).await;
    assert_eq!(org.budget(sales).await.budget_available, 0.0);

    org.fund(team, 1.0, BudgetPeriod::Yearly).await;
    let budget = org.budget(sales).await;
    assert_eq!(
        (budget.budget_distributed, budget.budget_available),
        (51.0, 0.0)
    );
    org.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn the_right_to_set_budgets_changes_nothing_else() {
    let org = Organization::create().await;
    let top = org.add(org.owner, None, vec![]).await.unwrap();
    let team = org.add(org.owner, Some(top), vec![]).await.unwrap();
    let elsewhere = org.add(org.owner, None, vec![]).await.unwrap();
    org.fund(top, 100.0, BudgetPeriod::Monthly).await;
    let [finance, team_finance, blind, blind_manager] = std::array::from_fn(|_| Uuid::new_v4());
    org.person_with(finance, "Finance Admin", &[], None).await;
    org.person_with(
        team_finance,
        "Team finance",
        &["departments:view", "budget:allocate"],
        Some(top),
    )
    .await;
    org.person_with(blind, "Blind finance", &["budget:allocate"], None)
        .await;
    org.person_with(
        blind_manager,
        "Blind manager",
        &["departments:manage", "budget:allocate"],
        None,
    )
    .await;

    let budget = |usd| DepartmentUpdate {
        budget_allocated: Some(usd),
        budget_period: Some(BudgetPeriod::Weekly),
        action_on_exceed: Some(ActionOnExceed::Warn),
        ..no_change()
    };
    for (person, department, usd) in [
        (finance, team, 40.0),
        (finance, top, 120.0),
        (team_finance, team, 50.0),
    ] {
        org.update(person, department, budget(usd))
            .await
            .expect("a budget alone");
        assert_eq!(org.budget(department).await.budget_allocated, usd);
    }

    let before = org.stored(team).await;
    for (what, req) in [
        ("nothing", no_change()),
        (
            "name",
            DepartmentUpdate {
                name: Some("Mine".into()),
                ..budget(60.0)
            },
        ),
        (
            "description",
            DepartmentUpdate {
                description: Some("Mine".into()),
                ..budget(60.0)
            },
        ),
        (
            "parent",
            DepartmentUpdate {
                parent_id: Some(elsewhere),
                ..budget(60.0)
            },
        ),
        (
            "admins",
            DepartmentUpdate {
                admin_ids: Some(vec![finance]),
                ..budget(60.0)
            },
        ),
        (
            "retention",
            DepartmentUpdate {
                retention_days: Some(1),
                ..budget(60.0)
            },
        ),
        (
            "models",
            DepartmentUpdate {
                allowed_models: Some(vec![]),
                ..budget(60.0)
            },
        ),
    ] {
        assert!(
            matches!(
                org.update(finance, team, req).await,
                Err(AuthError::PermissionDenied)
            ),
            "{what}"
        );
    }
    for (what, person, department) in [
        ("the top of its own scope", team_finance, top),
        ("another tree", team_finance, elsewhere),
        ("a department it can't see", blind, team),
        ("one it manages but can't see", blind_manager, team),
        ("no rights", org.member, team),
    ] {
        assert!(
            matches!(
                org.update(person, department, budget(60.0)).await,
                Err(AuthError::PermissionDenied)
            ),
            "{what}"
        );
    }
    let renamed = DepartmentUpdate {
        name: Some("Renamed".into()),
        ..budget(60.0)
    };
    assert!(matches!(
        org.update(blind_manager, team, renamed).await,
        Err(AuthError::PermissionDenied)
    ));
    assert!(org.add(finance, Some(top), vec![]).await.is_err());
    assert!(org.relocate(finance, team, elsewhere).await.is_err());
    assert!(org.delete(finance, team).await.is_err());
    assert_eq!(org.stored(team).await, before);
    org.remove().await;
}

// An editor that isn't told would save its own default and could stop a budget from blocking.
#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn every_department_answer_says_what_happens_when_the_budget_is_used_up() {
    let org = Organization::create().await;
    let team = org.add(org.owner, None, vec![org.manager]).await.unwrap();
    for action in [ActionOnExceed::Block, ActionOnExceed::Warn] {
        let set = DepartmentUpdate {
            budget_allocated: Some(10.0),
            action_on_exceed: Some(action),
            ..no_change()
        };
        let saved = org.update(org.owner, team, set).await.expect("save");
        assert_eq!(saved.action_on_exceed, action);

        for actor in [org.owner, org.manager] {
            let all = || DepartmentListQuery {
                parent_id: None,
                include_children: true,
                search: None,
                sort: None,
                ascending: None,
            };
            let whole = || DepartmentTreeQuery {
                root_id: None,
                max_depth: None,
            };
            let state = || State(org.state.clone());
            let mut said = Vec::new();
            if actor == org.owner {
                let (_, Json(list)) = list_departments(claims(actor), state(), Query(all()))
                    .await
                    .expect("list");
                let (_, Json(tree)) = get_departments_tree(claims(actor), state(), Query(whole()))
                    .await
                    .expect("tree");
                said.extend(list.departments.iter().map(|d| d.action_on_exceed));
                said.extend(tree.tree.iter().map(|d| d.action_on_exceed));
            } else {
                let (_, Json(list)) =
                    get_my_administered_departments_list(claims(actor), state(), Query(all()))
                        .await
                        .expect("own list");
                let (_, Json(tree)) =
                    get_my_administered_departments_tree(claims(actor), state(), Query(whole()))
                        .await
                        .expect("own tree");
                said.extend(list.departments.iter().map(|d| d.action_on_exceed));
                said.extend(tree.tree.iter().map(|d| d.action_on_exceed));
            }
            assert_eq!(said, [action, action]);
        }
    }
    org.remove().await;
}
