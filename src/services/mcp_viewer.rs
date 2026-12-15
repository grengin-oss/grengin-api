// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::mcp::McpServer,
    models::{
        mcp_access_policies::{self, McpAccessType},
        users,
    },
    services::visible_departments::VisibleDepartments,
};

// connection_config may hold plaintext headers and the url or status may embed a key, so a
// department-scoped viewer gets only what identifies the connector.
pub fn visible_server_dto(visible: &VisibleDepartments, server: McpServer) -> McpServer {
    if *visible == VisibleDepartments::All {
        return server;
    }
    McpServer {
        connection_config: public_connection_config(&server.connection_config),
        client_id: None,
        client_secret_preview: None,
        url: None,
        status_message: None,
        ..server
    }
}

fn public_connection_config(config: &Value) -> Value {
    let mut public = Map::new();
    if let Some(key) = config.get("grengin_connector_key") {
        public.insert("grengin_connector_key".into(), key.clone());
    }
    if let Some(manifest) = config.pointer("/connector_plugin/manifest") {
        let identity: Map<String, Value> = ["id", "version", "presentation"]
            .into_iter()
            .filter_map(|field| Some((field.to_string(), manifest.get(field)?.clone())))
            .collect();
        public.insert(
            "connector_plugin".into(),
            serde_json::json!({ "manifest": identity }),
        );
    }
    Value::Object(public)
}

// Rules for other departments, their people and org-wide roles stay hidden from a scoped viewer.
pub async fn visible_rules(
    db: &DatabaseConnection,
    visible: &VisibleDepartments,
    rules: Vec<mcp_access_policies::Model>,
) -> Result<Vec<mcp_access_policies::Model>, AuthError> {
    let VisibleDepartments::Within(departments) = visible else {
        return Ok(rules);
    };
    let members: HashSet<Uuid> = visible
        .limit_users(users::Entity::find())
        .select_only()
        .column(users::Column::Id)
        .filter(users::Column::Id.is_in(rules.iter().filter_map(|rule| rule.user_id)))
        .into_tuple::<Uuid>()
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("rule members lookup error: {e}");
            AuthError::DbTimeout
        })?
        .into_iter()
        .collect();
    Ok(rules
        .into_iter()
        .filter(|rule| match rule.access_type {
            McpAccessType::Role => false,
            McpAccessType::Department => rule
                .department_id
                .is_some_and(|department| departments.contains(&department)),
            McpAccessType::User => rule.user_id.is_some_and(|user| members.contains(&user)),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json,
        extract::{Path, Query, State},
    };
    use sea_orm::{ConnectionTrait, PaginatorTrait, TransactionTrait};
    use serde_json::json;

    use crate::{
        auth::claims::Claims,
        dto::{
            common::PaginationQuery, connector_console::ConnectorPeopleQuery, mcp::ListServersQuery,
        },
        handlers::{admin_department, admin_mcp, admin_users, mcp},
        models::auth_audit_events,
        services::{
            connector_console_helpers::ConnectorConsoleService,
            department_helpers::tests::security_test_settings,
            department_members::move_users_into_department, test_database::FreshDatabase,
        },
        state::{AppState, SharedState},
    };

    #[test]
    fn scoped_viewer_config_keeps_identity_and_drops_every_secret() {
        let config = json!({
            "grengin_connector_key": "gmail",
            "transport_config": {"headers": {"Authorization": "Bearer s3cret"}},
            "oauth": {"client_secret": "s3cret"},
            "db_url": "s3cret",
            "connector_plugin": {
                "configuration": {"token": "s3cret"},
                "manifest": {
                    "id": "gmail",
                    "version": "1.0.0",
                    "presentation": {"suggested_prompts": ["Hi"]},
                    "transport": {"url": "https://s3cret.example"}
                }
            }
        });
        assert_eq!(
            public_connection_config(&config),
            json!({
                "grengin_connector_key": "gmail",
                "connector_plugin": {"manifest": {
                    "id": "gmail",
                    "version": "1.0.0",
                    "presentation": {"suggested_prompts": ["Hi"]}
                }}
            })
        );
        assert_eq!(
            public_connection_config(&json!({"env": "s3cret"})),
            json!({})
        );
    }

    struct Workspace {
        fresh: FreshDatabase,
        state: SharedState,
        admin: Uuid,
        viewer: Uuid,
        colleague: Uuid,
        outsider: Uuid,
        unassigned: Uuid,
        left: Uuid,
        sales: Uuid,
        support: Uuid,
        server: Uuid,
        tool: Uuid,
    }

    impl Workspace {
        async fn create() -> Self {
            let fresh = FreshDatabase::create().await;
            let [
                admin,
                viewer,
                colleague,
                outsider,
                unassigned,
                left,
                sales,
                support,
                server,
                tool,
            ] = std::array::from_fn(|_| Uuid::new_v4());
            let mut sql = format!(
                r#"INSERT INTO departments (id, name, description, path, depth, "createdAt", "updatedAt")
                     VALUES ('{sales}', 'Sales', '', 'sales', 0, now(), now()),
                            ('{support}', 'Support', '', 'support', 0, now(), now());"#
            );
            for (id, name, department, status) in [
                (admin, "admin", Some(sales), "active"),
                (viewer, "viewer", None, "active"),
                (colleague, "colleague", Some(sales), "active"),
                (outsider, "outsider", Some(support), "active"),
                (unassigned, "unassigned", None, "active"),
                (left, "left", None, "deleted"),
            ] {
                let department = department.map_or("NULL".into(), |id| format!("'{id}'"));
                sql.push_str(&format!(
                    r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "departmentId", "createdAt", "updatedAt", "lastLoginAt")
                         VALUES ('{id}', '{status}', '{name}@example.invalid', true, false, {department}, now(), now(), now());
                       INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                         SELECT gen_random_uuid(), '{id}', id, NULL, '{id}', now(), now() FROM roles WHERE name = 'User';"#
                ));
            }
            sql.push_str(&format!(
                r#"INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                     SELECT gen_random_uuid(), '{admin}'::uuid, id, '{sales}'::uuid, '{admin}'::uuid, now(), now() FROM roles WHERE name = 'Department Admin'
                     UNION ALL
                     SELECT gen_random_uuid(), '{viewer}'::uuid, id, NULL, '{viewer}'::uuid, now(), now() FROM roles WHERE name IN ('IT Admin', 'Observer');
                   INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", url, enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                     VALUES ('{server}', 'Gmail', 'http', '{{"grengin_connector_key":"gmail","transport_config":{{"headers":{{"Authorization":"s3cret"}}}}}}', 'https://s3cret.example', true, 1, 'explicit_only', now(), now());
                   INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
                     VALUES ('{tool}', '{server}', 'Gmail', 'search', 'search', '{{}}', '{{}}', true, true, false, now(), now());"#
            ));
            for (target, column, target_id) in
                [("server", "serverId", server), ("tool", "toolId", tool)]
            {
                for (kind, subject, subject_id) in [
                    ("department", "departmentId", sales),
                    ("department", "departmentId", support),
                    ("user", "userId", colleague),
                    ("user", "userId", outsider),
                ] {
                    sql.push_str(&format!(
                        r#"INSERT INTO mcp_access_policies (id, "targetType", "{column}", "accessType", permission, "{subject}", "inheritDepartments", "createdAt")
                             VALUES (gen_random_uuid(), '{target}', '{target_id}', '{kind}', 'full', '{subject_id}', true, now());"#
                    ));
                }
                sql.push_str(&format!(
                    r#"INSERT INTO mcp_access_policies (id, "targetType", "{column}", "accessType", permission, "roleId", "roleName", "inheritDepartments", "createdAt")
                         SELECT gen_random_uuid(), '{target}', '{target_id}', 'role', 'full', id, name, false, now() FROM roles WHERE name = 'Observer';"#
                ));
            }
            for user in [colleague, outsider, outsider] {
                sql.push_str(&format!(
                    r#"INSERT INTO mcp_executions (id, "serverId", "serverName", "toolName", "userId", "isError", "executedAt", "createdAt")
                         VALUES (gen_random_uuid(), '{server}', 'Gmail', 'search', '{user}', false, now() - interval '1 hour', now());"#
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
                admin,
                viewer,
                colleague,
                outsider,
                unassigned,
                left,
                sales,
                support,
                server,
                tool,
            }
        }

        async fn listed_users(&self, actor: Uuid, search: Option<&str>) -> HashSet<Uuid> {
            let mut query: PaginationQuery = serde_json::from_value(json!({})).unwrap();
            query.search = search.map(str::to_string);
            let (_, Json(page)) =
                admin_users::get_users(claims(actor), Query(query), State(self.state.clone()))
                    .await
                    .expect("user list");
            assert_eq!(page.total, page.users.len() as u64);
            page.users.into_iter().map(|user| user.id).collect()
        }

        async fn add_to(&self, department: Uuid, users: Vec<Uuid>) -> Result<(), AuthError> {
            admin_department::add_users_in_department(
                claims(self.admin),
                State(self.state.clone()),
                Path(department),
                Json(users),
            )
            .await
            .map(|_| ())
        }

        async fn department_of(&self, user: Uuid) -> Option<Uuid> {
            users::Entity::find_by_id(user)
                .one(&self.fresh.db)
                .await
                .unwrap()
                .unwrap()
                .department_id
        }
    }

    fn claims(user_id: Uuid) -> Claims {
        Claims {
            sub: "viewer".into(),
            name: None,
            user_id,
            exp: usize::MAX,
        }
    }

    fn subjects(rules: &[crate::dto::mcp::McpAccessRule]) -> HashSet<Uuid> {
        rules
            .iter()
            .filter_map(|rule| rule.department_id.or(rule.user_id).or(rule.role_id))
            .collect()
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn department_admin_sees_connectors_for_their_department_only() {
        let w = Workspace::create().await;
        let own = HashSet::from([w.sales, w.colleague]);

        let servers = |actor| {
            mcp::list_mcp_servers(
                claims(actor),
                State(w.state.clone()),
                Query(serde_json::from_value::<ListServersQuery>(json!({})).unwrap()),
            )
        };
        let scoped = serde_json::to_string(&servers(w.admin).await.expect("servers").0).unwrap();
        assert!(scoped.contains("Gmail") && scoped.contains("grengin_connector_key"));
        assert!(!scoped.contains("s3cret"), "{scoped}");
        let full = serde_json::to_string(&servers(w.viewer).await.expect("servers").0).unwrap();
        assert!(full.contains("s3cret"), "org-wide viewers are unchanged");
        assert!(matches!(
            servers(w.colleague).await,
            Err(AuthError::PermissionDenied)
        ));
        let one = mcp::get_mcp_server(claims(w.admin), State(w.state.clone()), Path(w.server))
            .await
            .expect("server");
        assert!(!serde_json::to_string(&one.0).unwrap().contains("s3cret"));

        let (_, Json(access)) = admin_mcp::get_mcp_server_access(
            claims(w.admin),
            State(w.state.clone()),
            Path(w.server),
        )
        .await
        .expect("server access");
        assert_eq!(access.rules.len(), 2);
        let tools = mcp::get_mcp_server_tools_access(
            claims(w.admin),
            State(w.state.clone()),
            Path(w.server),
        )
        .await
        .expect("tools access");
        assert_eq!(subjects(&tools.0[0].rules), own);
        let tool = mcp::get_mcp_tool_access(claims(w.admin), State(w.state.clone()), Path(w.tool))
            .await
            .expect("tool access");
        assert_eq!(subjects(&tool.0.rules), own);

        let console = ConnectorConsoleService::new(&w.state);
        let overview = console.overview(w.admin, w.server).await.expect("overview");
        assert_eq!(subjects(&overview.access.rules), own);
        assert_eq!(
            (overview.active_user_count, overview.usage.tool_calls),
            (2, 1)
        );
        let overview = console
            .overview(w.viewer, w.server)
            .await
            .expect("overview");
        assert_eq!(overview.access.rules.len(), 5);
        assert_eq!(
            (overview.active_user_count, overview.usage.tool_calls),
            (5, 3)
        );

        let people = console
            .people(w.admin, w.server, ConnectorPeopleQuery::default())
            .await
            .expect("people");
        assert_eq!(people.total, 2);
        assert_eq!(
            people
                .people
                .iter()
                .map(|p| p.user_id)
                .collect::<HashSet<_>>(),
            HashSet::from([w.admin, w.colleague])
        );
        w.fresh.remove().await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn department_admin_lists_and_takes_in_unassigned_users_but_not_other_teams() {
        let w = Workspace::create().await;
        assert_eq!(
            w.listed_users(w.admin, None).await,
            HashSet::from([w.admin, w.colleague, w.unassigned]),
            "an unassigned IT Admin stays hidden"
        );
        assert!(w.listed_users(w.admin, Some("outsider")).await.is_empty());
        assert!(w.listed_users(w.admin, Some("left")).await.is_empty());
        assert_eq!(w.listed_users(w.viewer, None).await.len(), 6);

        for (department, user) in [
            (w.sales, w.outsider),
            (w.support, w.unassigned),
            (w.sales, w.viewer),
        ] {
            let before = w.department_of(user).await;
            assert!(matches!(
                w.add_to(department, vec![user]).await,
                Err(AuthError::PermissionDenied)
            ));
            assert_eq!(w.department_of(user).await, before);
        }
        w.add_to(w.sales, vec![w.unassigned])
            .await
            .expect("an unassigned user can be taken in");
        assert_eq!(w.department_of(w.unassigned).await, Some(w.sales));
        assert!(matches!(
            w.add_to(w.sales, vec![w.left]).await,
            Err(AuthError::ResourceNotFound)
        ));
        assert_eq!(w.department_of(w.left).await, None);
        w.fresh.remove().await;
    }

    // The viewer's roles hold permissions the admin lacks, which refuses the move by itself. These
    // roles hold none, so only the rule shared with the list can refuse.
    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn an_unassigned_person_hidden_from_the_list_cannot_be_moved() {
        let w = Workspace::create().await;
        let role = Uuid::new_v4();
        w.fresh
            .db
            .execute_unprepared(&format!(
                r#"INSERT INTO roles (id, name, "isSystem", "createdAt", "updatedAt")
                     VALUES ('{role}', 'Fire Warden', false, now(), now());
                   INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                     SELECT gen_random_uuid(), '{unassigned}'::uuid, '{role}'::uuid, NULL::uuid, '{viewer}'::uuid, now(), now()
                     UNION ALL
                     SELECT gen_random_uuid(), '{viewer}'::uuid, id, NULL, '{viewer}'::uuid, now(), now() FROM roles WHERE name = 'Super Admin';"#,
                unassigned = w.unassigned,
                viewer = w.viewer,
            ))
            .await
            .expect("role fixtures");
        assert!(!w.listed_users(w.admin, None).await.contains(&w.unassigned));
        assert!(matches!(
            w.add_to(w.sales, vec![w.colleague, w.unassigned]).await,
            Err(AuthError::PermissionDenied)
        ));
        assert_eq!(w.department_of(w.unassigned).await, None);
        move_users_into_department(&w.fresh.db, w.viewer, w.sales, &[w.unassigned])
            .await
            .expect("an org-wide admin can move anyone");
        w.fresh.remove().await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn taking_in_a_user_waits_for_and_respects_another_admins_move() {
        let w = Workspace::create().await;
        let other_move = w.fresh.db.begin().await.unwrap();
        other_move
            .execute_unprepared(&format!(
                r#"UPDATE users SET "departmentId" = '{}' WHERE id = '{}'"#,
                w.support, w.unassigned
            ))
            .await
            .unwrap();
        let (taken_in, _) = tokio::join!(w.add_to(w.sales, vec![w.unassigned]), async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            other_move.commit().await.unwrap();
        });
        assert!(matches!(taken_in, Err(AuthError::PermissionDenied)));
        assert_eq!(w.department_of(w.unassigned).await, Some(w.support));
        w.fresh.remove().await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_move_needs_only_one_connection_and_checks_rights_after_waiting() {
        let w = Workspace::create().await;
        let pool = w.fresh.single_connection().await;
        let moving = [w.unassigned];
        move_users_into_department(&pool, w.admin, w.sales, &moving)
            .await
            .expect("the move doesn't wait for its own connection");
        assert_eq!(w.department_of(w.unassigned).await, Some(w.sales));

        let holder = w.fresh.db.begin().await.unwrap();
        holder
            .execute_unprepared(&format!(
                "SELECT 1 FROM users WHERE id = '{}' FOR UPDATE",
                w.unassigned
            ))
            .await
            .unwrap();
        let (moved, _) = tokio::join!(
            move_users_into_department(&pool, w.admin, w.sales, &moving),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                w.fresh
                    .db
                    .execute_unprepared(&format!(
                        r#"DELETE FROM user_role_assignments WHERE "userId" = '{}'"#,
                        w.admin
                    ))
                    .await
                    .unwrap();
                holder.commit().await.unwrap();
            }
        );
        assert!(
            matches!(moved, Err(AuthError::PermissionDenied)),
            "{moved:?}"
        );
        let refusals = auth_audit_events::Entity::find()
            .filter(auth_audit_events::Column::Event.eq("auth.permission_denied"))
            .filter(auth_audit_events::Column::ActorId.eq(w.admin))
            .count(&w.fresh.db)
            .await
            .unwrap();
        assert_eq!(refusals, 1, "the refusal is logged");
        pool.close().await.unwrap();
        w.fresh.remove().await;
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn connected_means_someone_the_viewer_can_see_is_connected() {
        let w = Workspace::create().await;
        let connected = async |actor| {
            let listed = mcp::list_mcp_servers(
                claims(actor),
                State(w.state.clone()),
                Query(serde_json::from_value::<ListServersQuery>(json!({})).unwrap()),
            )
            .await
            .expect("servers")
            .0
            .servers[0]
                .connected;
            let one = mcp::get_mcp_server(claims(actor), State(w.state.clone()), Path(w.server))
                .await
                .expect("server")
                .0
                .connected;
            let people = ConnectorConsoleService::new(&w.state)
                .people(actor, w.server, ConnectorPeopleQuery::default())
                .await
                .expect("people")
                .connected;
            assert_eq!((listed, one), (people > 0, people > 0));
            people
        };
        let run = async |sql: String| w.fresh.db.execute_unprepared(&sql).await.expect("fixture");
        let direct = |user| {
            format!(
                r#"INSERT INTO mcp_connections (id, "serverId", "serverName", "userId", connected, "accessToken", "createdAt", "updatedAt")
                     VALUES (gen_random_uuid(), '{}', 'Gmail', '{user}', true, 'sealed', now(), now())"#,
                w.server
            )
        };
        let brokered = |user| {
            format!(
                r#"INSERT INTO connectors (id, "userId", "connectorKey", "catalogVersion", "serverId", status, scopes, "expiresAt", "connectedAt", "createdAt", "updatedAt")
                     VALUES (gen_random_uuid(), '{user}', 'gmail', '1.0.0', '{}', 'connected', '[]', now() - interval '1 hour', now(), now(), now())"#,
                w.server
            )
        };
        for (config, sign_in) in [
            (
                r#"{"grengin_connector_key":"gmail"}"#,
                &brokered as &dyn Fn(Uuid) -> String,
            ),
            ("{}", &direct),
        ] {
            run(format!(
                r#"UPDATE mcp_servers SET "connectionConfig" = '{config}'"#
            ))
            .await;
            assert_eq!(
                (connected(w.admin).await, connected(w.viewer).await),
                (0, 0)
            );
            run(sign_in(w.outsider)).await;
            assert_eq!(
                (connected(w.admin).await, connected(w.viewer).await),
                (0, 1)
            );
            run(sign_in(w.colleague)).await;
            assert_eq!(
                (connected(w.admin).await, connected(w.viewer).await),
                (1, 2)
            );
        }
        w.fresh.remove().await;
    }
}
