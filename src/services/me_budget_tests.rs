// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeSet, time::Duration};

use axum::{
    Json,
    extract::{Path, State},
};
use chrono::Utc;
use rust_decimal::Decimal;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, QueryFilter, QuerySelect, Statement,
    TransactionTrait,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    auth::{claims::Claims, error::AuthError},
    dto::admin_department::DepartmentUpdate,
    handlers::{
        admin_department::update_department,
        admin_department_budgets::get_monthly_budget_summary,
        me::{get_my_budget, request_my_budget_raise},
    },
    models::{
        departments::{self, BudgetPeriod},
        notifications,
    },
    services::{
        budget_allocation::period_bounds, department_helpers::tests::security_test_settings,
        test_database::FreshDatabase,
    },
    state::{AppState, SharedState},
};

// Company has 100 a month and blocks. Its Sales team has 80 of that a month, and Sales' Field team
// shares the Sales budget. People are named after the role they hold and where.
struct Workspace {
    fresh: FreshDatabase,
    state: SharedState,
    company: Uuid,
    sales: Uuid,
    field: Uuid,
    member: Uuid,
    owner: Uuid,
    finance: Uuid,
}

impl Workspace {
    async fn create() -> Self {
        let fresh = FreshDatabase::create().await;
        let [company, sales, field, member, owner, finance] =
            std::array::from_fn(|_| Uuid::new_v4());
        let state = AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        let w = Self {
            fresh,
            state,
            company,
            sales,
            field,
            member,
            owner,
            finance,
        };
        w.run(&format!(
            r#"INSERT INTO departments (id, name, description, "parentId", path, depth, "budgetAllocated", "budgetPeriod", "actionOnExceed", "createdAt", "updatedAt")
                 VALUES ('{company}', 'Company', '', NULL, 'company', 0, 100, 'monthly', 'block', now(), now()),
                        ('{sales}', 'Sales', '', '{company}', 'company.sales', 1, 80, 'monthly', 'block', now(), now()),
                        ('{field}', 'Field', '', '{sales}', 'company.sales.field', 2, 0, 'monthly', 'block', now(), now());"#
        ))
        .await;
        w.person(member, "member", "User", None).await;
        w.person(owner, "owner", "Super Admin", None).await;
        w.person(finance, "finance", "Finance Admin", None).await;
        w
    }

    async fn run(&self, sql: &str) {
        self.fresh.db.execute_unprepared(sql).await.expect(sql);
    }

    async fn person(&self, id: Uuid, name: &str, role: &str, scope: Option<Uuid>) {
        let scope = scope.map_or("NULL".to_string(), |scope| format!("'{scope}'"));
        self.run(&format!(
            r#"INSERT INTO users (id, status, email, name, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{id}', 'active', '{name}@example.invalid', '{name}', true, false, now(), now(), now());
               INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                 SELECT gen_random_uuid(), '{id}', id, {scope}, '{id}', now(), now() FROM roles WHERE name = '{role}';"#
        ))
        .await;
    }

    async fn put_member_in(&self, department: Uuid) {
        self.run(&format!(
            r#"UPDATE users SET "departmentId" = '{department}' WHERE id = '{}'"#,
            self.member
        ))
        .await;
    }

    async fn spend(&self, department: Uuid, usd: i64) {
        self.put_member_in(department).await;
        self.run(&format!(
            r#"INSERT INTO usage_logs (id, identifier, "userId", "modelProvider", "modelName", "requestTokens", "responseTokens", "totalTokens", "costUsd", "latencyMs", "timestamp", status)
                 VALUES (gen_random_uuid(), 'x', '{}', 'p', 'm', 0, 0, 0, {usd}, 0, now(), 'charged')"#,
            self.member
        ))
        .await;
    }

    async fn fund(&self, department: Uuid, usd: i64, period: &str) {
        self.run(&format!(
            r#"UPDATE departments SET "budgetAllocated" = {usd}, "budgetPeriod" = '{period}' WHERE id = '{department}'"#
        ))
        .await;
    }

    async fn meter(&self, department: Uuid) -> Value {
        self.put_member_in(department).await;
        let Json(budget) = get_my_budget(claims(self.member), State(self.state.clone()))
            .await
            .expect("budget");
        serde_json::to_value(budget).unwrap()
    }

    async fn ask(&self) -> Result<Value, AuthError> {
        request_my_budget_raise(claims(self.member), State(self.state.clone()))
            .await
            .map(|Json(result)| serde_json::to_value(result).unwrap())
    }

    // Asks while someone else holds the Sales budget, and makes the change before letting go of it.
    async fn ask_while_waiting(&self, change: &str) -> Result<Value, AuthError> {
        let holder = self.fresh.db.begin().await.expect("begin");
        holder
            .execute_unprepared(&format!(
                "SELECT id FROM departments WHERE id = '{}' FOR UPDATE",
                self.sales
            ))
            .await
            .expect("hold the budget");
        let (answer, ()) = tokio::join!(self.ask(), async {
            let someone_waits = "SELECT 1 AS waiting FROM pg_locks \
                 WHERE NOT granted AND transactionid = pg_current_xact_id()::xid";
            tokio::time::timeout(Duration::from_secs(20), async {
                while holder
                    .query_one(Statement::from_string(DbBackend::Postgres, someone_waits))
                    .await
                    .expect("locks")
                    .is_none()
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the request waits for the budget");
            holder.execute_unprepared(change).await.expect(change);
            holder.commit().await.expect("let go of the budget");
        });
        answer
    }

    async fn save_budget(&self, actor: Uuid, usd: f32) -> Result<(), AuthError> {
        update_department(
            claims(actor),
            State(self.state.clone()),
            Path(self.sales),
            Json(DepartmentUpdate {
                name: None,
                description: None,
                parent_id: None,
                admin_ids: None,
                budget_allocated: Some(usd),
                budget_period: None,
                action_on_exceed: None,
                retention_days: None,
                allowed_models: None,
            }),
        )
        .await
        .map(|_| ())
    }

    async fn summary(&self) -> Value {
        let (_, Json(summary)) =
            get_monthly_budget_summary(claims(self.finance), State(self.state.clone()))
                .await
                .expect("summary");
        serde_json::to_value(summary).unwrap()
    }

    // The people who can save any budget here, in the order `asked` lists them.
    fn approvers(&self) -> Vec<Uuid> {
        let mut approvers = vec![self.owner, self.finance];
        approvers.sort_unstable();
        approvers
    }

    async fn asked(&self, department: Uuid) -> Vec<Uuid> {
        let mut asked: Vec<Uuid> = notifications::Entity::find()
            .select_only()
            .column(notifications::Column::UserId)
            .filter(notifications::Column::Kind.eq("budget.raise_requested"))
            .filter(notifications::Column::DepartmentId.eq(department))
            .into_tuple()
            .all(&self.fresh.db)
            .await
            .expect("notifications");
        asked.sort_unstable();
        asked
    }

    async fn allocated(&self, department: Uuid) -> Decimal {
        departments::Entity::find_by_id(department)
            .select_only()
            .column(departments::Column::BudgetAllocated)
            .into_tuple()
            .one(&self.fresh.db)
            .await
            .expect("department")
            .expect("department row")
    }

    async fn cached_available(&self, department: Uuid) -> Decimal {
        departments::Entity::find_by_id(department)
            .select_only()
            .column(departments::Column::BudgetAvailable)
            .into_tuple()
            .one(&self.fresh.db)
            .await
            .expect("department")
            .expect("department row")
    }

    async fn remove(self) {
        drop(self.state);
        self.fresh.remove().await;
    }
}

fn claims(user_id: Uuid) -> Claims {
    Claims {
        sub: "me-budget".into(),
        name: None,
        user_id,
        exp: usize::MAX,
    }
}

fn assert_amounts(actual: &Value, expected: Value) {
    for (field, expected) in expected.as_object().unwrap() {
        let (a, e) = (&actual[field], expected);
        match (a.as_f64(), e.as_f64()) {
            (Some(a), Some(e)) => assert!((a - e).abs() < 0.0001, "{field}: {a} is not {e}"),
            _ => assert_eq!(a, e, "{field}"),
        }
    }
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn money_handed_to_another_team_is_not_shown_as_spent() {
    let w = Workspace::create().await;
    assert_amounts(
        &w.meter(w.company).await,
        json!({"limit": 20.0, "spent": 0.0, "remaining": 20.0, "used_ratio": 0.0,
               "status": "on_track", "blocked": false}),
    );
    w.spend(w.company, 17).await;
    assert_amounts(
        &w.meter(w.company).await,
        json!({"limit": 20.0, "spent": 17.0, "remaining": 3.0, "used_ratio": 0.85,
               "status": "low", "blocked": false}),
    );
    w.fund(w.sales, 100, "monthly").await;
    assert_amounts(
        &w.meter(w.company).await,
        json!({"limit": 0.0, "remaining": 0.0, "used_ratio": 1.0,
               "status": "exhausted", "blocked": true}),
    );
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_team_without_its_own_budget_sees_the_one_it_shares() {
    let w = Workspace::create().await;
    w.spend(w.field, 20).await;
    let meter = w.meter(w.field).await;
    assert_amounts(
        &meter,
        json!({"configured": true, "department_name": "Sales", "period": "monthly",
               "limit": 80.0, "spent": 20.0, "used_ratio": 0.25}),
    );
    assert_eq!(meter["department_id"], json!(w.sales));

    w.fund(w.company, 0, "monthly").await;
    w.fund(w.sales, 0, "monthly").await;
    assert_eq!(
        w.meter(w.field).await,
        json!({"configured": false, "blocked": false})
    );
    assert!(matches!(
        w.ask().await,
        Err(AuthError::InvalidRequest { field: "budget" })
    ));
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn reading_the_meter_changes_nothing() {
    let w = Workspace::create().await;
    w.spend(w.sales, 30).await;
    let before = w.cached_available(w.sales).await;
    w.meter(w.sales).await;
    assert_eq!(w.cached_available(w.sales).await, before);
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_raise_request_reaches_only_people_who_can_grant_it() {
    let w = Workspace::create().await;
    let [
        own_admin,
        parent_admin,
        other_admin,
        suspended,
        viewer,
        blind,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    let other = Uuid::new_v4();
    w.run(&format!(
        r#"INSERT INTO departments (id, name, description, "parentId", path, depth, "budgetAllocated", "budgetPeriod", "actionOnExceed", "createdAt", "updatedAt")
             VALUES ('{other}', 'Other', '', NULL, 'other', 0, 0, 'monthly', 'block', now(), now());"#
    ))
    .await;
    w.person(own_admin, "own", "Department Admin", Some(w.sales))
        .await;
    w.person(parent_admin, "parent", "Department Admin", Some(w.company))
        .await;
    w.person(other_admin, "other", "Department Admin", Some(other))
        .await;
    w.person(suspended, "suspended", "Finance Admin", None)
        .await;
    w.person(viewer, "viewer", "Observer", None).await;
    w.run(
        r#"INSERT INTO roles (id, name, "isSystem", "createdAt", "updatedAt")
             VALUES (gen_random_uuid(), 'Blind manager', false, now(), now());
           INSERT INTO role_permissions ("roleId", "permissionId")
             SELECT r.id, p.id FROM roles r, permissions p
             WHERE r.name = 'Blind manager'
               AND p.domain || ':' || p.action IN ('departments:manage', 'budget:allocate');"#,
    )
    .await;
    w.person(blind, "blind", "Blind manager", None).await;
    w.run(&format!(
        "UPDATE users SET status = 'suspended' WHERE id = '{suspended}'"
    ))
    .await;

    w.spend(w.field, 80).await;
    let result = w.ask().await.expect("request");
    assert_eq!(
        result,
        json!({"department_id": w.sales, "notified": 3, "already_requested": false})
    );
    assert_eq!(
        BTreeSet::from_iter(w.asked(w.sales).await),
        BTreeSet::from([w.owner, w.finance, parent_admin])
    );

    for (person, usd) in [(w.owner, 85.0), (parent_admin, 90.0), (w.finance, 92.0)] {
        w.save_budget(person, usd)
            .await
            .expect("a notified person can save the increase");
    }
    for person in [own_admin, other_admin, viewer, blind] {
        assert!(matches!(
            w.save_budget(person, 95.0).await,
            Err(AuthError::PermissionDenied)
        ));
        assert_eq!(w.allocated(w.sales).await, Decimal::from(92), "not saved");
    }
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_request_nobody_can_grant_says_so() {
    let w = Workspace::create().await;
    w.run(&format!(
        "UPDATE users SET status = 'suspended' WHERE id IN ('{}', '{}')",
        w.owner, w.finance
    ))
    .await;
    w.spend(w.sales, 80).await;
    for _ in 0..2 {
        assert_eq!(
            w.ask().await.expect("request"),
            json!({"department_id": w.sales, "notified": 0, "already_requested": false})
        );
    }
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_request_that_waited_follows_the_member_to_the_new_team() {
    let w = Workspace::create().await;
    let other = Uuid::new_v4();
    w.run(&format!(
        r#"INSERT INTO departments (id, name, description, "parentId", path, depth, "budgetAllocated", "budgetPeriod", "actionOnExceed", "createdAt", "updatedAt")
             VALUES ('{other}', 'Other', '', NULL, 'other', 0, 50, 'monthly', 'block', now(), now());"#
    ))
    .await;
    w.spend(w.sales, 80).await;
    let result = w
        .ask_while_waiting(&format!(
            r#"UPDATE users SET "departmentId" = '{other}' WHERE id = '{}'"#,
            w.member
        ))
        .await
        .expect("request");
    assert_eq!(
        result,
        json!({"department_id": other, "notified": 2, "already_requested": false})
    );
    assert_eq!(w.asked(other).await, w.approvers());
    assert!(w.asked(w.sales).await.is_empty(), "the old team");
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_request_that_waited_does_not_ask_for_a_removed_budget() {
    let w = Workspace::create().await;
    w.spend(w.sales, 80).await;
    let result = w
        .ask_while_waiting(&format!(
            r#"UPDATE departments SET "budgetAllocated" = 0 WHERE id = '{}'"#,
            w.sales
        ))
        .await
        .expect("request");
    assert_eq!(result["department_id"], json!(w.company));
    assert!(w.asked(w.sales).await.is_empty(), "the removed budget");

    w.fund(w.sales, 80, "monthly").await;
    let result = w
        .ask_while_waiting(r#"UPDATE departments SET "budgetAllocated" = 0"#)
        .await;
    assert!(matches!(
        result,
        Err(AuthError::InvalidRequest { field: "budget" })
    ));
    assert!(w.asked(w.sales).await.is_empty(), "no budget at all");
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn chat_is_said_to_resume_only_when_every_used_up_budget_has_reset() {
    let w = Workspace::create().await;
    w.spend(w.sales, 100).await;
    let ends = |period| json!(period_bounds(&period, Utc::now()).1);
    // The last day of a longer period ends both, so the dates are compared and not the names.
    for (company, sales, last) in [
        ("daily", "monthly", BudgetPeriod::Monthly),
        ("monthly", "daily", BudgetPeriod::Monthly),
        ("yearly", "monthly", BudgetPeriod::Yearly),
    ] {
        w.fund(w.company, 100, company).await;
        w.fund(w.sales, 80, sales).await;
        let meter = w.meter(w.field).await;
        assert_eq!(meter["period_end"], ends(last), "{company} above {sales}");
        assert_eq!(meter["blocked"], json!(true));
        assert_eq!(
            w.ask().await.expect("request")["department_id"],
            meter["department_id"]
        );
    }

    // Once the lower budget is raised, or only warns, the one above is all there is to wait for.
    w.fund(w.company, 100, "daily").await;
    w.fund(w.sales, 101, "monthly").await;
    let meter = w.meter(w.field).await;
    assert_eq!(meter["department_name"], json!("Company"));
    assert_eq!(meter["period_end"], ends(BudgetPeriod::Daily));
    w.fund(w.sales, 80, "monthly").await;
    w.run(&format!(
        r#"UPDATE departments SET "actionOnExceed" = 'warn' WHERE id = '{}'"#,
        w.sales
    ))
    .await;
    assert_eq!(
        w.meter(w.field).await["period_end"],
        ends(BudgetPeriod::Daily)
    );
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_budget_above_that_pauses_the_team_is_the_one_to_raise() {
    let w = Workspace::create().await;
    w.spend(w.company, 90).await;
    w.spend(w.sales, 10).await;
    assert_amounts(
        &w.meter(w.sales).await,
        json!({"department_name": "Company", "limit": 100.0, "spent": 100.0, "remaining": 0.0,
               "used_ratio": 1.0, "status": "exhausted", "blocked": true}),
    );
    let result = w.ask().await.expect("request");
    assert_eq!(result["department_id"], json!(w.company));
    assert_eq!(w.asked(w.company).await, w.approvers());
    assert!(w.asked(w.sales).await.is_empty());
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn requests_repeat_only_after_the_budget_changed() {
    let w = Workspace::create().await;
    w.fund(w.sales, 80, "yearly").await;
    w.spend(w.sales, 80).await;
    let results = futures_util::future::join_all((0..8).map(|_| w.ask())).await;
    let sent = results
        .into_iter()
        .filter(|result| result.as_ref().expect("request")["already_requested"] == json!(false))
        .count();
    assert_eq!(sent, 1, "requests at the same moment");
    assert_eq!(w.asked(w.sales).await, w.approvers());

    w.fund(w.sales, 90, "yearly").await;
    w.spend(w.sales, 10).await;
    assert_eq!(
        w.ask().await.expect("request")["already_requested"],
        json!(false),
        "the first request was granted and that budget is used up too"
    );
    assert_eq!(
        w.ask().await.expect("request")["already_requested"],
        json!(true)
    );
    assert_eq!(w.asked(w.sales).await.len(), 4);
    w.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn the_monthly_summary_counts_shared_money_once() {
    let w = Workspace::create().await;
    w.spend(w.company, 5).await;
    w.spend(w.field, 20).await;
    assert_amounts(
        &w.summary().await,
        json!({"total_allocated": 100.0, "total_used": 25.0, "used_ratio": 0.25,
               "department_count": 2}),
    );
    // A weekly share still comes out of the monthly budget above it.
    w.fund(w.sales, 80, "weekly").await;
    assert_amounts(
        &w.summary().await,
        json!({"total_allocated": 100.0, "total_used": 25.0, "department_count": 1}),
    );
    w.fund(w.company, 1000, "yearly").await;
    w.fund(w.sales, 80, "monthly").await;
    assert_amounts(
        &w.summary().await,
        json!({"total_allocated": 80.0, "total_used": 20.0, "department_count": 1}),
    );
    w.fund(w.sales, 0, "monthly").await;
    assert_amounts(
        &w.summary().await,
        json!({"total_allocated": 0.0, "total_used": 0.0, "used_ratio": 0.0,
               "department_count": 0}),
    );
    w.remove().await;
}
