// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect};
use serde_json::json;
use uuid::Uuid;

use crate::{
    auth::{
        claims::Claims,
        encryption::{decrypt_key, encrypt_key},
        error::AuthError,
        permissions::{
            PERMISSION_SYSTEM_MAINTAIN, ROLE_DEPARTMENT_ADMIN, ROLE_FINANCE_ADMIN, ROLE_HR_ADMIN,
            ROLE_IT_ADMIN, ROLE_OBSERVER, ROLE_SUPER_ADMIN, ROLE_USER,
        },
    },
    dto::admin_roles::UserRoleAssignmentInput,
    handlers::{
        admin_ai, admin_audit, admin_department, admin_roles, admin_sso_provider, admin_users,
        branding, mcp,
    },
    models::{mcp_servers, notifications, permissions, roles, users},
    services::{
        department_helpers::tests::security_test_settings, notifications::emit_budget_alerts,
        role_assignment::load_role_permission_keys,
        role_definitions::give_super_admin_every_permission, test_database::FreshDatabase,
    },
    state::{AppState, HIDDEN_SECRET, SharedState},
};

const PEOPLE: &[(&str, &str)] = &[
    ("owner", ROLE_SUPER_ADMIN),
    ("hr", ROLE_HR_ADMIN),
    ("it", ROLE_IT_ADMIN),
    ("finance", ROLE_FINANCE_ADMIN),
    ("observer", ROLE_OBSERVER),
    ("lead", ROLE_DEPARTMENT_ADMIN),
    ("sublead", ROLE_DEPARTMENT_ADMIN),
    ("member", ROLE_USER),
    ("submember", ROLE_USER),
];

struct Workspace {
    fresh: FreshDatabase,
    state: SharedState,
    sales: Uuid,
    emea: Uuid,
}

fn denied<T>(result: Result<T, AuthError>) -> bool {
    matches!(result, Err(AuthError::PermissionDenied))
}

impl Workspace {
    async fn create() -> Self {
        let fresh = FreshDatabase::create().await;
        let [sales, emea] = std::array::from_fn(|_| Uuid::new_v4());
        let mut sql = format!(
            r#"INSERT INTO departments (id, name, description, path, depth, "parentId", "budgetAllocated", "budgetAvailable", "createdAt", "updatedAt")
                 VALUES ('{sales}', 'Sales', '', 'sales', 0, NULL, 100, 0, now(), now()),
                        ('{emea}', 'EMEA', '', 'sales.emea', 1, '{sales}', 0, 0, now(), now());"#
        );
        for (name, role) in PEOPLE {
            let (department, scope) = match *name {
                "lead" => (Some(sales), Some(sales)),
                "member" => (Some(sales), None),
                "sublead" => (Some(emea), Some(emea)),
                "submember" => (Some(emea), None),
                _ => (None, None),
            };
            let quoted =
                |id: Option<Uuid>| id.map_or("NULL::uuid".into(), |id| format!("'{id}'::uuid"));
            sql.push_str(&format!(
                r#"INSERT INTO users (id, status, email, name, "emailVerified", "mfaEnabled", "departmentId", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES (gen_random_uuid(), 'active', '{name}@example.invalid', '{name}', true, false, {}, now(), now(), now());
                   INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                     SELECT gen_random_uuid(), u.id, r.id, CASE WHEN r.name = 'Department Admin' THEN {} END, u.id, now(), now()
                     FROM users u, roles r WHERE u.name = '{name}' AND r.name IN ('User', '{role}');"#,
                quoted(department),
                quoted(scope),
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
            sales,
            emea,
        }
    }

    async fn user(&self, name: &str) -> users::Model {
        users::Entity::find()
            .filter(users::Column::Name.eq(name))
            .one(&self.fresh.db)
            .await
            .unwrap()
            .expect("user")
    }

    async fn claims(&self, name: &str) -> Claims {
        Claims {
            sub: name.into(),
            name: None,
            user_id: self.user(name).await.id,
            exp: usize::MAX,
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

    async fn permissions_of(&self, name: &str) -> Vec<String> {
        let mut keys = load_role_permission_keys(&self.fresh.db, self.role(name).await.id)
            .await
            .unwrap();
        keys.sort_unstable();
        keys
    }

    async fn assign(
        &self,
        actor: &str,
        target: &str,
        role: &str,
        scope: Option<Uuid>,
    ) -> Result<Uuid, AuthError> {
        admin_roles::assign_role_to_user(
            self.claims(actor).await,
            State(self.state.clone()),
            Path(self.user(target).await.id),
            Json(UserRoleAssignmentInput {
                role_id: self.role(role).await.id,
                scope_department_id: scope,
            }),
        )
        .await
        .map(|(_, Json(assignment))| assignment.id)
    }

    async fn rename(&self, actor: &str, target: &str) -> Result<(), AuthError> {
        admin_users::update_user(
            self.claims(actor).await,
            State(self.state.clone()),
            Path(self.user(target).await.id),
            Json(serde_json::from_value(json!({ "name": target })).unwrap()),
        )
        .await
        .map(|_| ())
    }

    async fn set_status(&self, actor: &str, target: &str, status: &str) -> Result<(), AuthError> {
        admin_users::patch_user_status(
            self.claims(actor).await,
            State(self.state.clone()),
            Path(self.user(target).await.id),
            Json(serde_json::from_value(json!({ "status": status })).unwrap()),
        )
        .await
        .map(|_| ())
    }

    async fn remove_member(
        &self,
        actor: &str,
        department: Uuid,
        target: &str,
    ) -> Result<(), AuthError> {
        admin_department::remove_users_from_department(
            self.claims(actor).await,
            State(self.state.clone()),
            Path(department),
            Query(serde_json::from_value(json!({})).unwrap()),
            Json(vec![self.user(target).await.id]),
        )
        .await
        .map(|_| ())
    }

    fn encrypted(&self, secret: &str) -> String {
        encrypt_key(&self.state.settings.auth.app_key, secret.as_bytes()).expect("encrypt")
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn built_in_roles_hold_the_agreed_permissions() {
    let w = Workspace::create().await;
    for (role, expected) in [
        (
            ROLE_IT_ADMIN,
            "ai_platform:manage ai_platform:view analytics:view audit_logs:view chats:share \
             departments:view mcp_servers:admin mcp_servers:delegate mcp_servers:view \
             skills:manage skills:view sso_providers:manage sso_providers:view system:maintain \
             users:view",
        ),
        (
            ROLE_HR_ADMIN,
            "chats:share departments:manage departments:view roles:assign roles:view \
             users:manage users:view",
        ),
        (
            ROLE_FINANCE_ADMIN,
            "analytics:view budget:allocate budget:view chats:share departments:view users:view",
        ),
        (
            ROLE_DEPARTMENT_ADMIN,
            "analytics:view budget:allocate budget:view chats:share departments:manage \
             departments:view mcp_servers:delegate mcp_servers:view users:view",
        ),
        (
            ROLE_OBSERVER,
            "ai_platform:view analytics:view audit_logs:view budget:view chats:share \
             departments:view mcp_servers:view skills:view sso_providers:view users:view",
        ),
        (ROLE_USER, "chats:share"),
    ] {
        assert_eq!(
            w.permissions_of(role).await.join(" "),
            expected,
            "permissions of {role}"
        );
    }
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn hr_hands_out_three_roles_and_still_manages_the_people_who_hold_them() {
    let w = Workspace::create().await;
    w.fresh
        .db
        .execute_unprepared(
            r#"INSERT INTO roles (id, name, "isSystem", "createdAt", "updatedAt")
                 VALUES (gen_random_uuid(), 'Custom', false, now(), now())"#,
        )
        .await
        .unwrap();
    w.assign("hr", "submember", ROLE_DEPARTMENT_ADMIN, Some(w.emea))
        .await
        .expect("HR appoints a department admin");
    let observer = w
        .assign("hr", "member", ROLE_OBSERVER, None)
        .await
        .expect("HR appoints an observer");
    w.rename("hr", "member").await.expect("edit an observer");
    w.set_status("hr", "member", "deactivated")
        .await
        .expect("deactivate an observer");
    admin_roles::remove_role_from_user(
        w.claims("hr").await,
        State(w.state.clone()),
        Path((w.user("member").await.id, observer)),
    )
    .await
    .expect("HR takes the role back");

    for role in [
        ROLE_HR_ADMIN,
        ROLE_FINANCE_ADMIN,
        ROLE_IT_ADMIN,
        ROLE_SUPER_ADMIN,
        "Custom",
    ] {
        assert!(
            denied(w.assign("hr", "member", role, None).await),
            "HR must not assign {role}"
        );
    }
    assert!(
        denied(w.assign("hr", "hr", ROLE_OBSERVER, None).await),
        "nobody gives themselves a role"
    );
    for target in ["it", "finance", "owner"] {
        assert!(denied(w.rename("hr", target).await), "HR edited {target}");
        assert!(denied(w.assign("hr", target, ROLE_OBSERVER, None).await));
    }
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_department_admin_removes_members_but_does_not_touch_their_accounts() {
    let w = Workspace::create().await;
    for target in ["member", "submember"] {
        assert!(denied(w.rename("lead", target).await));
        assert!(denied(w.set_status("lead", target, "deactivated").await));
    }
    assert!(denied(w.remove_member("sublead", w.sales, "member").await));
    for (name, team) in [("lead", w.sales), ("sublead", w.emea)] {
        assert!(
            denied(w.remove_member(name, team, name).await),
            "{name} left its team's limits"
        );
        assert_eq!(w.user(name).await.department_id, Some(team));
    }
    w.assign("owner", "member", ROLE_DEPARTMENT_ADMIN, Some(w.sales))
        .await
        .expect("a second admin of the top-level team");
    assert!(denied(w.remove_member("lead", w.sales, "member").await));
    w.fresh
        .db
        .execute_unprepared(
            r#"DELETE FROM user_role_assignments WHERE "scopeDepartmentId" IS NOT NULL
                 AND "userId" = (SELECT id FROM users WHERE name = 'member')"#,
        )
        .await
        .unwrap();
    w.remove_member("sublead", w.emea, "submember")
        .await
        .expect("remove from a sub-team");
    assert_eq!(w.user("submember").await.department_id, Some(w.sales));
    w.remove_member("lead", w.sales, "member")
        .await
        .expect("remove from a top-level team");
    assert_eq!(w.user("member").await.department_id, None);
    for (name, team) in [("sublead", w.emea), ("lead", w.sales)] {
        w.remove_member("hr", team, name)
            .await
            .expect("HR unassigns directly");
        assert_eq!(w.user(name).await.department_id, None);
    }
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn an_observer_looks_at_settings_without_seeing_secrets() {
    let w = Workspace::create().await;
    let [server, provider] = std::array::from_fn(|_| Uuid::new_v4());
    let secret = w.encrypted("abcd-the-secret-wxyz");
    w.fresh
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO ai_engines (id, "displayName", "isEnabled", "engineKey", "apiKeyStatus", "apiKey", "whitelistModels", "defaultModel", "pluginConfig", "createdAt", "updatedAt")
                 VALUES (gen_random_uuid(), 'Custom', false, 'custom', 'valid', '{secret}', '{{}}', '', '{{"manifest": {{"headers": "s3cret"}}}}', now(), now());
               INSERT INTO sso_providers (id, provider, name, "clientId", "clientSecret", "issuerUrl", "redirectUrl", "allowedDomains", "isEnabled", "isDefault", "useGrenginProxy", "jitProvisioning", "createdAt", "updatedAt")
                 VALUES ('{provider}', 'acme', 'Acme', 'client', '{secret}', 'https://idp.example', 'https://app.example', '{{}}', false, false, false, true, now(), now());
               INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", "clientSecret", url, enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Gmail', 'http', '{{"transport_config": {{"headers": {{"X-Key": "s3cret"}}}}}}', '{secret}', 'https://s3cret.example', true, 1, 'explicit_only', now(), now());
               INSERT INTO mcp_executions (id, "serverId", "serverName", "toolName", arguments, result, "isError", "executedAt", "createdAt")
                 VALUES (gen_random_uuid(), '{server}', 'Gmail', 'search', '{{"q": "private"}}', '{{"mail": "private"}}', false, now(), now());
               INSERT INTO audit_logs (id, action, "resourceType", details, "createdAt")
                 VALUES (gen_random_uuid(), 'admin_mcp_server_updated', 'mcp_server', '{{"after": {{"connectionConfig": {{"headers": {{"X-Key": "s3cret"}}}}}}}}', now()),
                        (gen_random_uuid(), 'message_updated', 'message', '{{"before": {{"messageContent": "private"}}}}', now());"#
        ))
        .await
        .expect("settings");

    for (viewer, manages) in [("observer", false), ("it", true)] {
        let claims = || w.claims(viewer);
        let state = || State(w.state.clone());
        let (_, Json(engine)) =
            admin_ai::get_ai_engines_by_key(claims().await, Path("custom".into()), state())
                .await
                .expect("engine");
        assert!(engine.api_key_configured);
        assert_eq!(
            engine.api_key_preview.as_deref(),
            manages.then_some("abcd...wxyz")
        );
        assert_eq!(engine.plugin_config.is_some(), manages);

        let shown = if manages {
            "abcd...wxyz"
        } else {
            HIDDEN_SECRET
        };
        let (_, Json(providers)) = admin_sso_provider::get_sso_providers(claims().await, state())
            .await
            .expect("providers");
        let acme = providers.iter().find(|row| row.id == provider).unwrap();
        assert_eq!(acme.client_secret, shown);
        let (_, Json(acme)) =
            admin_sso_provider::get_sso_provider_by_id(claims().await, Path(provider), state())
                .await
                .expect("provider");
        assert_eq!(acme.client_secret.unwrap().value, shown);

        let Json(connector) = mcp::get_mcp_server(claims().await, state(), Path(server))
            .await
            .expect("connector");
        let Json(listed) = mcp::list_mcp_servers(
            claims().await,
            state(),
            Query(serde_json::from_value(json!({})).unwrap()),
        )
        .await
        .expect("connectors");
        for connector in [&connector, &listed.servers[0]] {
            let text = serde_json::to_string(connector).unwrap();
            assert_eq!(text.contains("s3cret"), manages);
            assert_eq!(text.contains("abcd"), manages);
        }

        let Json(log) = mcp::list_mcp_server_executions(
            claims().await,
            state(),
            Path(server),
            Query(serde_json::from_value(json!({})).unwrap()),
        )
        .await
        .expect("connector log");
        assert_eq!(log.total, 1);

        let (_, Json(audit)) = admin_audit::get_audit_logs(
            claims().await,
            Query(serde_json::from_value(json!({})).unwrap()),
            state(),
        )
        .await
        .expect("audit log");
        assert_eq!(audit.total, 2);
        let text = serde_json::to_string(&audit).unwrap();
        assert!(
            !text.contains("s3cret") && !text.contains("private"),
            "{text}"
        );
        for format in ["json", "csv"] {
            let export = admin_audit::export_audit_logs(
                claims().await,
                Query(serde_json::from_value(json!({ "format": format })).unwrap()),
                state(),
            )
            .await
            .expect("audit export");
            let body = axum::body::to_bytes(export.into_body(), usize::MAX)
                .await
                .unwrap();
            let text = String::from_utf8(body.to_vec()).unwrap();
            assert!(text.contains("admin_mcp_server_updated"));
            assert!(
                !text.contains("s3cret") && !text.contains("private"),
                "{text}"
            );
        }
        assert!(!serde_json::to_string(&log).unwrap().contains("private"));

        let _ = branding::get_admin_branding(claims().await, state())
            .await
            .expect("branding");
        let change = branding::update_branding(
            claims().await,
            state(),
            Json(serde_json::from_value(json!({ "name": "Renamed" })).unwrap()),
        )
        .await;
        assert_eq!(denied(change), !manages);
    }
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn saving_a_connector_with_its_secret_preview_keeps_the_secret() {
    let w = Workspace::create().await;
    let server = Uuid::new_v4();
    let save = async |secret: String| {
        let _ = mcp::update_mcp_server(
            w.claims("it").await,
            State(w.state.clone()),
            Path(server),
            Json(
                serde_json::from_value(json!({ "name": "Renamed", "client_secret": secret }))
                    .unwrap(),
            ),
        )
        .await
        .expect("save");
        let stored = mcp_servers::Entity::find_by_id(server)
            .one(&w.fresh.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.name, "Renamed");
        stored
            .client_secret
            .map(|value| decrypt_key(&w.state.settings.auth.app_key, &value).unwrap())
    };
    w.fresh
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", url, enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'CRM', 'http', '{{}}', 'https://mcp.example.com', false, 0, 'explicit_only', now(), now());"#
        ))
        .await
        .unwrap();
    assert_eq!(save("<empty>".into()).await, None);
    for secret in ["abcd-the-secret-wxyz", "short"] {
        assert_eq!(save(secret.into()).await.as_deref(), Some(secret));
        let Json(shown) =
            mcp::get_mcp_server(w.claims("it").await, State(w.state.clone()), Path(server))
                .await
                .unwrap();
        let preview = shown.client_secret_preview.unwrap();
        assert_ne!(preview, secret);
        assert_eq!(save(preview).await.as_deref(), Some(secret));
    }
    assert_eq!(save(String::new()).await, None);
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn super_admin_regains_a_permission_that_was_not_granted() {
    let w = Workspace::create().await;
    let catalog = permissions::Entity::find().all(&w.fresh.db).await.unwrap();
    w.fresh
        .db
        .execute_unprepared(
            r#"DELETE FROM role_permissions
                 WHERE "roleId" = (SELECT id FROM roles WHERE name = 'Super Admin')
                   AND "permissionId" IN (SELECT id FROM permissions WHERE domain = 'system');
               UPDATE users SET "effectivePermissions" = '{}'"#,
        )
        .await
        .unwrap();
    for _ in 0..2 {
        give_super_admin_every_permission(&w.fresh.db)
            .await
            .expect("sync");
        let held = w.permissions_of(ROLE_SUPER_ADMIN).await;
        assert_eq!(held.len(), catalog.len());
        assert!(held.contains(&PERMISSION_SYSTEM_MAINTAIN.to_string()));
    }
    assert!(w.user("owner").await.effective_permissions.is_none());
    assert!(w.user("member").await.effective_permissions.is_some());
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn budget_alerts_reach_the_team_and_people_who_may_see_budgets() {
    let w = Workspace::create().await;
    emit_budget_alerts(&w.state, w.sales).await.expect("alert");
    let reached: HashSet<Uuid> = notifications::Entity::find()
        .select_only()
        .column(notifications::Column::UserId)
        .into_tuple::<Uuid>()
        .all(&w.fresh.db)
        .await
        .unwrap()
        .into_iter()
        .collect();
    let mut expected = HashSet::new();
    for name in ["owner", "finance", "observer", "lead", "member"] {
        expected.insert(w.user(name).await.id);
    }
    assert_eq!(reached, expected);
    w.fresh.remove().await;
}
