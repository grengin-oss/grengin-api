// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashSet, sync::Arc};

use sea_orm::{ConnectionTrait, EntityTrait};
use uuid::Uuid;

use crate::{
    dto::{
        connector_console::{ConnectorPeopleQuery, ConnectorToolUpdate},
        mcp::{McpAccessRuleInput, McpServerAccessUpdate, McpSyncResult},
    },
    models::{
        mcp_access_policies::{self, McpAccessType, McpPermission},
        mcp_tools,
    },
    services::{
        connector_console_helpers::ConnectorConsoleService,
        department_helpers::tests::security_test_settings, mcp_access::replace_server_access,
        mcp_helpers::require_server_access, mcp_tool_sync::store_offered_tools,
        mcp_tools::load_mcp_tools, project_helpers::fetch_project_mcp_servers,
        test_database::FreshDatabase,
    },
    state::{AppState, SharedState},
};

struct Workspace {
    fresh: FreshDatabase,
    state: SharedState,
    admin: Uuid,
    member: Uuid,
    outsider: Uuid,
    sales: Uuid,
    server: Uuid,
    search: Uuid,
    project: Uuid,
}

impl Workspace {
    // A connector closed to everyone except for one tool, which `member` was given directly.
    async fn create() -> Self {
        let fresh = FreshDatabase::create().await;
        let [
            admin,
            member,
            outsider,
            sales,
            server,
            search,
            delete,
            project,
        ] = std::array::from_fn(|_| Uuid::new_v4());
        let mut sql = format!(
            r#"INSERT INTO departments (id, name, description, path, depth, "createdAt", "updatedAt")
                 VALUES ('{sales}', 'Sales', '', 'sales', 0, now(), now());"#
        );
        for (id, name, role) in [
            (admin, "admin", "Super Admin"),
            (member, "member", "User"),
            (outsider, "outsider", "User"),
        ] {
            sql.push_str(&format!(
                r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES ('{id}', 'active', '{name}@example.invalid', true, false, now(), now(), now());
                   INSERT INTO user_role_assignments (id, "userId", "roleId", "assignedBy", "createdAt", "updatedAt")
                     SELECT gen_random_uuid(), '{id}', id, '{id}', now(), now() FROM roles WHERE name = '{role}';"#
            ));
        }
        sql.push_str(&format!(
            r#"INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", url, enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                 VALUES ('{server}', 'Gmail', 'http', '{{"oauth_broker":{{}}}}', 'https://gmail.example', true, 2, 'explicit_only', now(), now());"#
        ));
        for (id, name, inherits) in [(search, "search", false), (delete, "delete", true)] {
            sql.push_str(&format!(
                r#"INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
                     VALUES ('{id}', '{server}', 'Gmail', '{name}', '{name}', '{{}}', '{{}}', true, true, {inherits}, now(), now());"#
            ));
        }
        sql.push_str(&format!(
            r#"INSERT INTO mcp_access_policies (id, "targetType", "toolId", "accessType", permission, "userId", "inheritDepartments", "createdAt")
                 VALUES (gen_random_uuid(), 'tool', '{search}', 'user', 'full', '{member}', true, now());
               INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                 VALUES ('{project}', 'Launch', 'other', 'team', '{admin}', now(), now());
               INSERT INTO project_mcp_servers (id, "projectId", "serverId", "createdAt")
                 VALUES (gen_random_uuid(), '{project}', '{server}', now());"#
        ));
        fresh.db.execute_unprepared(&sql).await.expect("fixture");
        let state = AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        Self {
            fresh,
            state,
            admin,
            member,
            outsider,
            sales,
            server,
            search,
            project,
        }
    }

    async fn run(&self, sql: &str) {
        self.fresh.db.execute_unprepared(sql).await.expect(sql);
    }

    async fn can_connect(&self, user: Uuid) -> bool {
        require_server_access(&self.state, user, self.server)
            .await
            .is_ok()
    }

    async fn sees_in_project(&self, user: Uuid) -> bool {
        !fetch_project_mcp_servers(self.project, user, &self.fresh.db)
            .await
            .expect("project connectors")
            .is_empty()
    }

    async fn offered_in_chat(&self, user: Uuid) -> HashSet<String> {
        load_mcp_tools(&self.state, user, &[self.server], &[])
            .await
            .expect("chat tools")
            .0
            .into_values()
            .map(|tool| tool.original_name)
            .collect()
    }

    async fn sync(&self, names: &[&'static str]) -> McpSyncResult {
        let schema = Arc::new(serde_json::Map::new());
        let offered = names
            .iter()
            .map(|name| rmcp::model::Tool::new(*name, "A tool", schema.clone()))
            .collect();
        store_offered_tools(&self.fresh.db, self.server, offered)
            .await
            .expect("sync")
    }

    async fn enabled_tools(&self) -> HashSet<String> {
        mcp_tools::Entity::find()
            .all(&self.fresh.db)
            .await
            .unwrap()
            .into_iter()
            .filter(|tool| tool.enabled)
            .map(|tool| tool.original_name)
            .collect()
    }

    async fn switch_search(&self, enabled: bool) {
        ConnectorConsoleService::new(&self.state)
            .update_tool(
                self.admin,
                self.server,
                self.search,
                ConnectorToolUpdate { enabled },
            )
            .await
            .expect("tool switch");
    }
}

fn names(names: &[&str]) -> HashSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn one_usable_tool_is_enough_to_connect_and_to_see_a_project_connector() {
    let w = Workspace::create().await;
    assert!(w.can_connect(w.member).await);
    assert!(w.sees_in_project(w.member).await);
    assert_eq!(w.offered_in_chat(w.member).await, names(&["search"]));
    assert!(!w.can_connect(w.outsider).await);
    assert!(!w.sees_in_project(w.outsider).await);
    assert!(w.offered_in_chat(w.outsider).await.is_empty());

    w.switch_search(false).await;
    assert!(!w.can_connect(w.member).await);
    assert!(!w.sees_in_project(w.member).await);
    w.fresh.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_disabled_connector_is_neither_offered_in_chat_nor_listed_in_projects() {
    let w = Workspace::create().await;
    w.run("UPDATE mcp_servers SET enabled = false").await;
    let (tools, servers) = load_mcp_tools(&w.state, w.member, &[w.server], &[])
        .await
        .expect("chat tools");
    assert!(tools.is_empty() && servers.is_empty());
    assert!(!w.can_connect(w.member).await);
    assert!(!w.sees_in_project(w.member).await);
    w.fresh.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_department_rule_can_be_saved_for_a_whole_connector() {
    let w = Workspace::create().await;
    let rule = |department_id| McpServerAccessUpdate {
        default_access: None,
        rules: Some(vec![McpAccessRuleInput {
            access_type: McpAccessType::Department,
            role_id: None,
            role_name: None,
            department_id: Some(department_id),
            user_id: None,
            permission: McpPermission::Full,
            inherit_departments: None,
        }]),
    };
    replace_server_access(&w.fresh.db, w.admin, w.server, rule(w.sales))
        .await
        .expect("department rule");
    let saved = mcp_access_policies::Entity::find()
        .all(&w.fresh.db)
        .await
        .unwrap();
    assert!(
        saved
            .iter()
            .any(|rule| rule.department_id == Some(w.sales) && rule.server_id == Some(w.server))
    );
    assert!(matches!(
        replace_server_access(&w.fresh.db, w.admin, w.server, rule(Uuid::new_v4())).await,
        Err(crate::auth::error::AuthError::ResourceNotFound)
    ));
    w.fresh.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_sync_keeps_an_admins_switch_and_restores_only_tools_that_had_gone_away() {
    let w = Workspace::create().await;
    w.switch_search(false).await;
    let result = w.sync(&["search", "delete", "create", "create"]).await;
    assert_eq!(
        (
            result.tools_added,
            result.tools_updated,
            result.tools_removed,
            result.total_tools
        ),
        (Some(1), Some(2), Some(0), Some(2))
    );
    assert_eq!(w.enabled_tools().await, names(&["delete", "create"]));

    assert_eq!(w.sync(&["create"]).await.tools_removed, Some(1));
    assert_eq!(w.enabled_tools().await, names(&["create"]));
    w.sync(&["search", "delete", "create"]).await;
    assert_eq!(w.enabled_tools().await, names(&["delete", "create"]));

    w.switch_search(true).await;
    w.sync(&["delete", "create"]).await;
    w.switch_search(false).await;
    w.sync(&["search", "delete", "create"]).await;
    assert_eq!(
        w.enabled_tools().await,
        names(&["delete", "create"]),
        "switching a missing tool off is an admin's choice too"
    );
    w.fresh.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn starter_connector_sign_ins_are_counted_while_the_broker_can_renew_them() {
    let w = Workspace::create().await;
    for (user, status) in [(w.member, "connected"), (w.outsider, "expired")] {
        w.run(&format!(
            r#"INSERT INTO connectors (id, "userId", "connectorKey", "catalogVersion", "serverId", status, scopes, "expiresAt", "connectedAt", "createdAt", "updatedAt")
                 VALUES (gen_random_uuid(), '{user}', 'gmail', '1.0.0', '{}', '{status}', '[]', now() - interval '1 hour', now(), now(), now())"#,
            w.server
        ))
        .await;
    }
    let people = ConnectorConsoleService::new(&w.state)
        .people(w.admin, w.server, ConnectorPeopleQuery::default())
        .await
        .expect("people");
    assert_eq!((people.total, people.connected), (3, 1));
    for person in people.people {
        let expected = if person.user_id == w.member {
            "connected"
        } else {
            "not_connected"
        };
        assert_eq!(
            serde_json::to_value(person.connection_state).unwrap(),
            expected
        );
    }
    w.fresh.remove().await;
}
