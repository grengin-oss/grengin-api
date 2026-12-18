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
            PERMISSION_ROLES_ASSIGN, PERMISSION_SYSTEM_MAINTAIN, ROLE_DEPARTMENT_ADMIN,
            ROLE_FINANCE_ADMIN, ROLE_HR_ADMIN, ROLE_IT_ADMIN, ROLE_OBSERVER, ROLE_SUPER_ADMIN,
            ROLE_USER,
        },
    },
    dto::admin_roles::{
        RoleBatchFailureReason, RoleBatchOperationType, UserRoleAssignmentBatchRequest,
        UserRoleAssignmentBatchResponse, UserRoleAssignmentInput,
    },
    handlers::{
        admin_ai, admin_audit, admin_department, admin_roles, admin_sso_provider, admin_users,
        branding, mcp,
    },
    models::{mcp_servers, notifications, permissions, roles, users},
    services::{
        authorization::{AuthorizationService, PermissionScopeMode},
        department_helpers::tests::security_test_settings,
        notifications::emit_budget_alerts,
        role_assignment::load_role_permission_keys,
        role_assignment_batch::RoleBatchFailure,
        role_definitions::give_super_admin_every_permission,
        test_database::FreshDatabase,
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
    w.remove_member("sublead", w.emea, "submember")
        .await
        .expect("remove from a sub-team");
    assert_eq!(w.user("submember").await.department_id, Some(w.sales));
    for name in ["member", "submember"] {
        assert!(
            denied(w.remove_member("lead", w.sales, name).await),
            "{name} left every team's limits"
        );
        assert_eq!(w.user(name).await.department_id, Some(w.sales));
    }
    for (name, team) in [("sublead", w.emea), ("lead", w.sales), ("member", w.sales)] {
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

impl Workspace {
    async fn batch(
        &self,
        actor: &str,
        target: &str,
        add: &[(&str, Option<Uuid>)],
        remove: &[Uuid],
    ) -> Result<UserRoleAssignmentBatchResponse, RoleBatchFailure> {
        let mut inputs = Vec::new();
        for (role, scope) in add {
            inputs.push(UserRoleAssignmentInput {
                role_id: self.role(role).await.id,
                scope_department_id: *scope,
            });
        }
        admin_roles::apply_user_role_batch(
            self.claims(actor).await,
            State(self.state.clone()),
            Path(self.user(target).await.id),
            Json(UserRoleAssignmentBatchRequest {
                add: inputs,
                remove: remove.to_vec(),
            }),
        )
        .await
        .map(|Json(batch)| batch)
    }

    // Each assignment as (role name, scope, assignment id), sorted.
    async fn held(&self, target: &str) -> Vec<(String, Option<Uuid>, Uuid)> {
        let (_, Json(list)) = admin_roles::list_user_role_assignments(
            self.claims("owner").await,
            State(self.state.clone()),
            Path(self.user(target).await.id),
        )
        .await
        .expect("assignments");
        let mut held: Vec<_> = list
            .assignments
            .into_iter()
            .map(|a| (a.role_name, a.scope_department_id, a.id))
            .collect();
        held.sort();
        held
    }
}

fn refused(
    result: Result<UserRoleAssignmentBatchResponse, RoleBatchFailure>,
) -> (AuthError, RoleBatchOperationType, RoleBatchFailureReason) {
    let failure = result.err().expect("refused");
    let operation = failure.operation.expect("failed operation");
    (failure.error, operation.operation, operation.reason)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_role_moves_from_all_departments_to_specific_ones_in_one_batch() {
    let w = Workspace::create().await;
    let everywhere = w
        .assign("owner", "member", ROLE_OBSERVER, None)
        .await
        .expect("observer everywhere");
    let moves: [(&str, Option<Uuid>); 2] = [
        (ROLE_OBSERVER, Some(w.sales)),
        (ROLE_OBSERVER, Some(w.emea)),
    ];

    let batch = w
        .batch("owner", "member", &moves, &[everywhere])
        .await
        .unwrap_or_else(|f| panic!("{:?}", f.error));
    assert_eq!(batch.added.len(), 2);
    assert_eq!(batch.removed, vec![everywhere]);
    let held = w.held("member").await;
    let mut scopes: Vec<_> = held
        .iter()
        .filter(|(role, ..)| role == ROLE_OBSERVER)
        .map(|(_, scope, _)| *scope)
        .collect();
    scopes.sort();
    let mut expected = vec![Some(w.sales), Some(w.emea)];
    expected.sort();
    assert_eq!(scopes, expected);
    let mut returned: Vec<_> = batch
        .assignments
        .into_iter()
        .map(|a| (a.role_name, a.scope_department_id, a.id))
        .collect();
    returned.sort();
    assert_eq!(
        returned, held,
        "the response is the full list after the batch"
    );

    let again = w
        .batch("owner", "member", &moves, &[])
        .await
        .unwrap_or_else(|f| panic!("{:?}", f.error));
    assert!(
        again.added.is_empty(),
        "adding what is held changes nothing"
    );
    assert_eq!(w.held("member").await, held);

    let observers = w.held("member").await;
    let back = w
        .batch(
            "owner",
            "member",
            &[(ROLE_OBSERVER, None)],
            &observers
                .iter()
                .filter(|(role, ..)| role == ROLE_OBSERVER)
                .map(|(.., id)| *id)
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap_or_else(|f| panic!("{:?}", f.error));
    assert_eq!(back.added.len(), 1);
    assert_eq!(back.removed.len(), 2);
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_refused_batch_changes_nothing_and_names_the_refused_change() {
    let w = Workspace::create().await;
    let everywhere = w
        .assign("owner", "member", ROLE_OBSERVER, None)
        .await
        .expect("observer everywhere");
    let before = w.held("member").await;
    let sales = Some(w.sales);

    let (error, kind, reason) = refused(
        w.batch(
            "owner",
            "member",
            &[(ROLE_IT_ADMIN, None)],
            &[Uuid::new_v4()],
        )
        .await,
    );
    assert!(matches!(error, AuthError::ResourceNotFound));
    assert_eq!(
        (kind, reason),
        (
            RoleBatchOperationType::Remove,
            RoleBatchFailureReason::AssignmentNotFound
        )
    );

    let (error, kind, reason) = refused(
        w.batch(
            "owner",
            "member",
            &[(ROLE_IT_ADMIN, None), (ROLE_OBSERVER, Some(Uuid::new_v4()))],
            &[],
        )
        .await,
    );
    assert!(matches!(error, AuthError::ResourceNotFound));
    assert_eq!(
        (kind, reason),
        (
            RoleBatchOperationType::Add,
            RoleBatchFailureReason::DepartmentNotFound
        )
    );

    let (error, _, reason) = refused(
        w.batch(
            "owner",
            "member",
            &[(ROLE_IT_ADMIN, None), (ROLE_OBSERVER, sales)],
            &[],
        )
        .await,
    );
    assert!(matches!(error, AuthError::DbConflict));
    assert_eq!(reason, RoleBatchFailureReason::ScopeConflict);

    let (error, _, reason) = refused(
        w.batch("owner", "member", &[(ROLE_OBSERVER, None)], &[everywhere])
            .await,
    );
    assert!(matches!(error, AuthError::DbConflict));
    assert_eq!(reason, RoleBatchFailureReason::AddedAndRemoved);

    let (error, _, reason) = refused(
        w.batch("owner", "member", &[(ROLE_DEPARTMENT_ADMIN, None)], &[])
            .await,
    );
    assert!(matches!(error, AuthError::DbConflict));
    assert_eq!(reason, RoleBatchFailureReason::DepartmentRequired);

    assert_eq!(w.held("member").await, before);
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_batch_allows_exactly_what_the_single_endpoints_allow() {
    let w = Workspace::create().await;
    let sales = Some(w.sales);
    let emea = Some(w.emea);
    let cases: [(&str, &str, &str, Option<Uuid>); 6] = [
        ("lead", "member", ROLE_OBSERVER, sales),
        ("lead", "member", ROLE_OBSERVER, None),
        ("sublead", "member", ROLE_OBSERVER, sales),
        ("hr", "member", ROLE_IT_ADMIN, None),
        ("hr", "submember", ROLE_DEPARTMENT_ADMIN, emea),
        ("it", "member", ROLE_OBSERVER, None),
    ];
    for (actor, target, role, scope) in cases {
        let before = w.held(target).await;
        let batch = w.batch(actor, target, &[(role, scope)], &[]).await;
        let after_batch = w.held(target).await;
        if let Ok(done) = &batch {
            let added: Vec<Uuid> = done.added.iter().map(|a| a.id).collect();
            w.batch("owner", target, &[], &added)
                .await
                .unwrap_or_else(|f| panic!("{:?}", f.error));
        }
        assert_eq!(w.held(target).await, before);
        let single = w.assign(actor, target, role, scope).await;
        assert_eq!(
            batch.is_ok(),
            single.is_ok(),
            "{actor} gives {target} {role} at {scope:?}"
        );
        match (&batch, &single) {
            (Ok(_), Ok(id)) => {
                assert_eq!(after_batch.len(), before.len() + 1);
                w.batch("owner", target, &[], &[*id])
                    .await
                    .unwrap_or_else(|f| panic!("{:?}", f.error));
            }
            (Err(failure), Err(error)) => {
                assert_eq!(after_batch, before);
                assert_eq!(failure.error.to_detail().0, error.to_detail().0);
                // Someone who may assign no role anywhere is refused before any change is looked at.
                let reason = failure.operation.as_ref().map(|operation| operation.reason);
                let assigns_somewhere = AuthorizationService::new(&w.fresh.db)
                    .user_has_permission(
                        w.user(actor).await.id,
                        PERMISSION_ROLES_ASSIGN,
                        None,
                        PermissionScopeMode::AllowAnyScope,
                    )
                    .await
                    .unwrap();
                let expected = assigns_somewhere.then_some(RoleBatchFailureReason::NotAllowed);
                assert_eq!(
                    reason, expected,
                    "{actor} gives {target} {role} at {scope:?}"
                );
            }
            _ => unreachable!(),
        }
    }

    let owner_grant = w
        .held("owner")
        .await
        .into_iter()
        .find(|(role, ..)| role == ROLE_SUPER_ADMIN)
        .map(|(.., id)| id)
        .expect("owner's super admin grant");
    let (error, kind, reason) = refused(w.batch("hr", "owner", &[], &[owner_grant]).await);
    assert!(denied::<()>(Err(error)));
    assert_eq!(
        (kind, reason),
        (
            RoleBatchOperationType::Remove,
            RoleBatchFailureReason::NotAllowed
        )
    );
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_batch_cannot_remove_every_super_admin() {
    let w = Workspace::create().await;
    let owner_grant = w
        .held("owner")
        .await
        .into_iter()
        .find(|(role, ..)| role == ROLE_SUPER_ADMIN)
        .map(|(.., id)| id)
        .expect("owner's grant");
    let (error, kind, reason) = refused(w.batch("owner", "owner", &[], &[owner_grant]).await);
    assert!(matches!(error, AuthError::LastActiveSuperAdmin));
    assert_eq!(
        (kind, reason),
        (
            RoleBatchOperationType::Remove,
            RoleBatchFailureReason::LastSuperAdmin
        )
    );

    let second = w
        .assign("owner", "member", ROLE_SUPER_ADMIN, None)
        .await
        .expect("second super admin");
    w.batch("owner", "owner", &[], &[owner_grant])
        .await
        .unwrap_or_else(|f| panic!("{:?}", f.error));
    let (error, ..) = refused(w.batch("member", "member", &[], &[second]).await);
    assert!(matches!(error, AuthError::LastActiveSuperAdmin));
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_batch_tells_a_caller_nothing_about_users_they_may_not_change() {
    let w = Workspace::create().await;
    let empty = w.batch("lead", "hr", &[], &[]).await;
    assert!(matches!(
        empty.err().map(|failure| failure.error),
        Some(AuthError::InvalidRequest { field: "add" })
    ));

    let sales = Some(w.sales);
    let answer = |result: Result<UserRoleAssignmentBatchResponse, RoleBatchFailure>| {
        let failure = result.err().expect("refused");
        (
            format!("{:?}", failure.error),
            serde_json::to_value(&failure.operation).expect("operation"),
        )
    };
    let unheld = answer(w.batch("lead", "hr", &[(ROLE_OBSERVER, sales)], &[]).await);
    w.assign("owner", "hr", ROLE_OBSERVER, None)
        .await
        .expect("observer everywhere");
    let held = answer(w.batch("lead", "hr", &[(ROLE_OBSERVER, sales)], &[]).await);
    assert_eq!(held.0, "PermissionDenied");
    assert_eq!(
        unheld, held,
        "the answer doesn't depend on what the user holds"
    );
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_scoped_admin_sees_only_the_assignments_they_could_change() {
    let w = Workspace::create().await;
    w.fresh
        .db
        .execute_unprepared(
            r#"INSERT INTO role_permissions ("roleId", "permissionId")
                 SELECT r.id, p.id FROM roles r, permissions p
                 WHERE r.name = 'Department Admin' AND p.domain = 'roles' AND p.action = 'assign'"#,
        )
        .await
        .expect("department admins assign roles");
    let sales_admin = [(ROLE_DEPARTMENT_ADMIN, Some(w.sales))];
    let batch = w
        .batch("lead", "member", &sales_admin, &[])
        .await
        .unwrap_or_else(|f| panic!("{:?}", f.error));
    assert!(!batch.assignments.is_empty());
    assert!(
        batch
            .assignments
            .iter()
            .all(|a| a.scope_department_id == Some(w.sales)),
        "{:?}",
        batch
            .assignments
            .iter()
            .map(|a| (&a.role_name, a.scope_department_id))
            .collect::<Vec<_>>()
    );
    let full = w
        .batch("owner", "member", &sales_admin, &[])
        .await
        .unwrap_or_else(|f| panic!("{:?}", f.error));
    assert_eq!(full.assignments.len(), w.held("member").await.len());
    assert!(full.assignments.len() > batch.assignments.len());
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_batch_for_a_deleted_user_is_refused() {
    let w = Workspace::create().await;
    w.fresh
        .db
        .execute_unprepared("UPDATE users SET status = 'deleted' WHERE name = 'submember'")
        .await
        .expect("delete");
    let result = w
        .batch("owner", "submember", &[(ROLE_OBSERVER, None)], &[])
        .await;
    assert!(matches!(
        result.err().map(|failure| failure.error),
        Some(AuthError::ResourceNotFound)
    ));
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn two_batches_at_once_cannot_both_mix_scopes() {
    let w = Workspace::create().await;
    let everywhere_add = [(ROLE_OBSERVER, None)];
    let sales_add = [(ROLE_OBSERVER, Some(w.sales))];
    for _ in 0..8 {
        let (everywhere, sales) = tokio::join!(
            w.batch("owner", "member", &everywhere_add, &[]),
            w.batch("owner", "member", &sales_add, &[]),
        );
        assert!(
            !(everywhere.is_ok() && sales.is_ok()),
            "only one of the two may win"
        );
        let observers: Vec<_> = w
            .held("member")
            .await
            .into_iter()
            .filter(|(role, ..)| role == ROLE_OBSERVER)
            .collect();
        assert_eq!(observers.len(), 1, "{observers:?}");
        let ids: Vec<Uuid> = observers.iter().map(|(.., id)| *id).collect();
        w.batch("owner", "member", &[], &ids)
            .await
            .unwrap_or_else(|f| panic!("{:?}", f.error));
    }
    w.fresh.remove().await;
}

async fn pin_prompt(w: &Workspace, name: &str, prompt: Uuid) -> Result<(), AuthError> {
    crate::handlers::me_prompts::set_my_system_prompt(
        w.claims(name).await,
        State(w.state.clone()),
        Json(crate::dto::prompts::UserPromptPreferenceRequest {
            prompt_id: Some(prompt),
            custom_prompt_text: None,
            is_active: Some(true),
        }),
    )
    .await
    .map(|_| ())
}

async fn delete_prompt(w: &Workspace, prompt: Uuid) -> Result<(), AuthError> {
    crate::handlers::admin_prompts::delete_role_prompt(
        w.claims("owner").await,
        Path(prompt),
        State(w.state.clone()),
    )
    .await
    .map(|_| ())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_member_pins_only_prompts_offered_to_them_and_deleting_one_drops_the_pins() {
    use crate::models::user_prompt_preferences;
    use sea_orm::PaginatorTrait;
    let w = Workspace::create().await;
    let [hr_prompt, base_prompt, sales_prompt] = std::array::from_fn(|_| Uuid::new_v4());
    w.fresh
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO role_prompts (id, name, "roleId", "promptText", "isSystem", "createdAt", "updatedAt", "usageCount")
                 SELECT '{hr_prompt}'::uuid, 'HR only', id, 'hr text', false, now(), now(), 0 FROM roles WHERE name = '{ROLE_HR_ADMIN}'
                 UNION ALL SELECT '{base_prompt}'::uuid, 'Everyone', id, 'hello', false, now(), now(), 0 FROM roles WHERE name = '{ROLE_USER}'
                 UNION ALL SELECT '{sales_prompt}'::uuid, 'Sales team', id, 'sell', false, now(), now(), 0 FROM roles WHERE name = '{ROLE_FINANCE_ADMIN}';
               INSERT INTO department_prompt_assignments (id, "departmentId", "promptId", priority, "createdAt", "updatedAt")
                 VALUES (gen_random_uuid(), '{}', '{sales_prompt}', 0, now(), now());"#,
            w.sales
        ))
        .await
        .expect("prompt fixture");

    assert!(denied(pin_prompt(&w, "member", hr_prompt).await));
    assert!(denied(pin_prompt(&w, "submember", sales_prompt).await));
    assert!(matches!(
        pin_prompt(&w, "member", Uuid::new_v4()).await,
        Err(AuthError::ResourceNotFound)
    ));
    pin_prompt(&w, "member", sales_prompt).await.unwrap();
    pin_prompt(&w, "member", base_prompt).await.unwrap();
    pin_prompt(&w, "hr", hr_prompt).await.unwrap();

    let pins = |prompt: Uuid| {
        user_prompt_preferences::Entity::find()
            .filter(user_prompt_preferences::Column::PromptId.eq(prompt))
            .count(&w.fresh.db)
    };
    delete_prompt(&w, hr_prompt).await.unwrap();
    assert_eq!(pins(hr_prompt).await.unwrap(), 0);
    delete_prompt(&w, base_prompt).await.unwrap();
    assert_eq!(pins(base_prompt).await.unwrap(), 0);
    assert!(matches!(
        delete_prompt(&w, sales_prompt).await,
        Err(AuthError::DbConflict)
    ));
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn an_email_in_use_cannot_be_invited_or_taken_again() {
    use crate::{dto::admin_user::UserCreate, services::admin_user_helpers::add_invited_user};
    let w = Workspace::create().await;
    let owner = w.user("owner").await.id;
    let invite = |email: &str| UserCreate {
        email: email.into(),
        name: "Ada".into(),
        department_id: None,
    };
    assert!(matches!(
        add_invited_user(&w.fresh.db, owner, invite(" MEMBER@Example.invalid ")).await,
        Err(AuthError::EmailAlreadyExist)
    ));
    assert!(matches!(
        change_email(&w, "member", "HR@example.invalid").await,
        Err(AuthError::EmailAlreadyExist)
    ));
    change_email(&w, "member", "Member@example.invalid")
        .await
        .unwrap();

    w.fresh
        .db
        .execute_unprepared("UPDATE users SET status = 'deleted' WHERE name = 'observer'")
        .await
        .unwrap();
    add_invited_user(&w.fresh.db, owner, invite("observer@example.invalid"))
        .await
        .unwrap();
    assert!(matches!(
        w.set_status("owner", "observer", "active").await,
        Err(AuthError::EmailAlreadyExist)
    ));
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn moving_a_funded_department_refreshes_both_old_and_new_parent_budgets() {
    use crate::{
        dto::admin_department::DepartmentMove,
        services::budget_allocation::refresh_all_budget_available,
    };
    use rust_decimal::Decimal;
    let w = Workspace::create().await;
    let ops = Uuid::new_v4();
    w.fresh
        .db
        .execute_unprepared(&format!(
            r#"UPDATE departments SET "budgetAllocated" = 40 WHERE id = '{}';
               INSERT INTO departments (id, name, description, path, depth, "parentId", "budgetAllocated", "budgetAvailable", "createdAt", "updatedAt")
                 VALUES ('{ops}', 'Ops', '', 'ops', 0, NULL, 100, 0, now(), now());"#,
            w.emea
        ))
        .await
        .unwrap();
    refresh_all_budget_available(&w.fresh.db).await.unwrap();
    assert_eq!(cached(&w, w.sales).await, Decimal::from(60));
    assert_eq!(cached(&w, ops).await, Decimal::from(100));

    admin_department::move_department(
        w.claims("owner").await,
        State(w.state.clone()),
        Path(w.emea),
        Json(DepartmentMove { new_parent_id: ops }),
    )
    .await
    .map(|_| ())
    .unwrap();
    assert_eq!(cached(&w, w.sales).await, Decimal::from(100));
    assert_eq!(cached(&w, ops).await, Decimal::from(60));
    w.fresh.remove().await;
}

async fn change_email(w: &Workspace, target: &str, email: &str) -> Result<(), AuthError> {
    admin_users::update_user(
        w.claims("owner").await,
        State(w.state.clone()),
        Path(w.user(target).await.id),
        Json(serde_json::from_value(json!({ "email": email })).unwrap()),
    )
    .await
    .map(|_| ())
}

async fn cached(w: &Workspace, id: Uuid) -> rust_decimal::Decimal {
    use crate::models::departments;
    departments::Entity::find_by_id(id)
        .select_only()
        .column(departments::Column::BudgetAvailable)
        .into_tuple::<rust_decimal::Decimal>()
        .one(&w.fresh.db)
        .await
        .unwrap()
        .expect("department")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn department_admin_lists_cannot_change_people_the_actor_may_not_manage() {
    let w = Workspace::create().await;
    w.fresh
        .db
        .execute_unprepared(
            r#"INSERT INTO role_permissions ("roleId", "permissionId")
                 SELECT hr.id, rp."permissionId" FROM roles hr, role_permissions rp
                 JOIN roles da ON da.id = rp."roleId"
                 WHERE hr.name = 'HR Admin' AND da.name = 'Department Admin'
               ON CONFLICT DO NOTHING"#,
        )
        .await
        .expect("HR Admin may grant Department Admin");
    let set_admins = |admins: Vec<Uuid>| {
        serde_json::from_value::<crate::dto::admin_department::DepartmentUpdate>(
            json!({ "admin_ids": admins }),
        )
        .unwrap()
    };
    let lead = w.user("lead").await.id;
    for outranks in ["owner", "it"] {
        let target = w.user(outranks).await.id;
        assert!(denied(
            admin_department::update_department(
                w.claims("hr").await,
                State(w.state.clone()),
                Path(w.sales),
                Json(set_admins(vec![lead, target])),
            )
            .await
            .map(|_| ())
        ));
    }
    admin_department::update_department(
        w.claims("hr").await,
        State(w.state.clone()),
        Path(w.sales),
        Json(set_admins(vec![lead, w.user("member").await.id])),
    )
    .await
    .map(|_| ())
    .unwrap();
    let created = admin_department::create_department(
        w.claims("hr").await,
        State(w.state.clone()),
        Json(
            serde_json::from_value(
                json!({ "name": "Ops", "description": "", "admin_ids": [w.user("owner").await.id] }),
            )
            .unwrap(),
        ),
    )
    .await
    .map(|_| ());
    assert!(denied(created));
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_member_learns_nothing_about_users_or_roles_from_admin_endpoints() {
    let w = Workspace::create().await;
    let target = w.user("hr").await.id;
    for user_id in [target, Uuid::new_v4()] {
        assert!(denied(
            admin_users::get_user_by_id(
                w.claims("member").await,
                State(w.state.clone()),
                Path(user_id),
            )
            .await
            .map(|_| ())
        ));
    }
    for role_id in [w.role(ROLE_DEPARTMENT_ADMIN).await.id, Uuid::new_v4()] {
        assert!(denied(
            admin_roles::assign_role_to_user(
                w.claims("member").await,
                State(w.state.clone()),
                Path(target),
                Json(UserRoleAssignmentInput {
                    role_id,
                    scope_department_id: None,
                }),
            )
            .await
            .map(|_| ())
        ));
    }
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_pinned_prompt_stops_applying_when_it_is_no_longer_offered() {
    let w = Workspace::create().await;
    let sales_prompt = Uuid::new_v4();
    w.fresh
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO role_prompts (id, name, "roleId", "promptText", "isSystem", "createdAt", "updatedAt", "usageCount")
                 SELECT '{sales_prompt}'::uuid, 'Sales team', id, 'sell', false, now(), now(), 0 FROM roles WHERE name = '{ROLE_FINANCE_ADMIN}';
               INSERT INTO department_prompt_assignments (id, "departmentId", "promptId", priority, "createdAt", "updatedAt")
                 VALUES (gen_random_uuid(), '{}', '{sales_prompt}', 0, now(), now());"#,
            w.sales
        ))
        .await
        .expect("prompt fixture");
    pin_prompt(&w, "member", sales_prompt).await.unwrap();
    let resolved = |w: &Workspace| {
        let db = w.fresh.db.clone();
        async move {
            let member = users::Entity::find()
                .filter(users::Column::Name.eq("member"))
                .one(&db)
                .await
                .unwrap()
                .expect("member");
            crate::services::system_prompts::resolve_system_prompt(&db, member.id)
                .await
                .unwrap()
                .and_then(|prompt| prompt.prompt_id)
        }
    };
    assert_eq!(resolved(&w).await, Some(sales_prompt));
    w.fresh
        .db
        .execute_unprepared(r#"UPDATE users SET "departmentId" = NULL WHERE name = 'member'"#)
        .await
        .unwrap();
    assert_ne!(resolved(&w).await, Some(sales_prompt));
    w.fresh.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_refused_batch_removal_does_not_reveal_the_role_it_held() {
    let w = Workspace::create().await;
    w.fresh
        .db
        .execute_unprepared(
            r#"INSERT INTO role_permissions ("roleId", "permissionId")
                 SELECT r.id, p.id FROM roles r, permissions p
                 WHERE r.name = 'Department Admin' AND p.domain = 'roles' AND p.action = 'assign'
               ON CONFLICT DO NOTHING"#,
        )
        .await
        .expect("Department Admin may assign roles");
    for (_, _, assignment) in w.held("hr").await {
        let Err(failure) = w.batch("lead", "hr", &[], &[assignment]).await else {
            panic!("lead may not remove HR's roles");
        };
        assert!(matches!(failure.error, AuthError::PermissionDenied));
        assert!(failure.operation.is_none_or(|operation| {
            operation.role_id.is_none() && operation.scope_department_id.is_none()
        }));
    }
    let Err(unknown) = w.batch("lead", "hr", &[], &[Uuid::new_v4()]).await else {
        panic!("lead may not probe HR's assignments");
    };
    assert!(matches!(unknown.error, AuthError::PermissionDenied));
    for (_, scope, assignment) in w.held("member").await {
        if scope.is_some() {
            continue;
        }
        let Err(failure) = w.batch("lead", "member", &[], &[assignment]).await else {
            panic!("lead may not remove an organization-wide role");
        };
        assert!(matches!(failure.error, AuthError::PermissionDenied));
        let operation = failure.operation.expect("names the refused removal");
        assert_eq!(
            (operation.role_id, operation.scope_department_id),
            (None, None)
        );
    }
    w.fresh.remove().await;
}
