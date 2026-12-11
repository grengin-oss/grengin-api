// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use chrono::Utc;
use sea_orm::{ActiveValue::Set, EntityTrait, ModelTrait};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    models::{
        mcp_servers::{self, McpDefaultAccess, McpTransportType},
        pending_starter_connectors,
    },
    services::mcp_plugin_helpers::{SaveOrigin, save_server},
    state::SharedState,
};

const FIRST_RETRY: Duration = Duration::from_secs(60);
const LONGEST_RETRY: Duration = Duration::from_secs(3600);

#[derive(Debug, PartialEq, Eq)]
enum Seeding {
    Finished,
    Retry,
}

enum Done {
    Installed,
    AlreadyInstalled,
    NotInCatalog,
    Withdrawn,
}

// A new workspace's migration queues the starter connectors. save_server deletes a row in the commit
// that installs its connector, so retries survive restarts and the first sign-in, and an admin's
// later removal sticks.
pub fn spawn_starter_connector_seeding(state: SharedState) {
    tokio::spawn(async move {
        let mut delay = FIRST_RETRY;
        while seed_pending(&state).await == Seeding::Retry {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(LONGEST_RETRY);
        }
    });
}

async fn seed_pending(state: &SharedState) -> Seeding {
    let Ok(pending) = pending_starter_connectors::Entity::find()
        .all(&state.database)
        .await
    else {
        return Seeding::Retry;
    };
    if pending.is_empty() {
        return Seeding::Finished;
    }
    let Ok(servers) = mcp_servers::Entity::find().all(&state.database).await else {
        return Seeding::Retry;
    };
    let mut outcome = Seeding::Finished;
    for row in pending {
        let key = row.plugin_id.clone();
        let installed = servers
            .iter()
            .any(|server| plugin_id(&server.connection_config) == Some(key.as_str()));
        let result = if installed {
            Ok(Done::AlreadyInstalled)
        } else {
            install(state, &key).await
        };
        match result {
            Ok(Done::Installed | Done::Withdrawn) => {}
            Ok(Done::AlreadyInstalled | Done::NotInCatalog) => {
                if row.delete(&state.database).await.is_err() {
                    outcome = Seeding::Retry;
                }
            }
            Err(error) => {
                eprintln!("starter connector {key} was not added yet: {error}");
                outcome = Seeding::Retry;
            }
        }
    }
    outcome
}

fn plugin_id(connection_config: &Value) -> Option<&str> {
    connection_config
        .pointer("/connector_plugin/manifest/id")
        .and_then(Value::as_str)
}

// Only a catalog index that loads and lacks the plugin retires it; any fetch error, a 404 included,
// is retried.
async fn install(state: &SharedState, key: &str) -> Result<Done, String> {
    let catalog = &state.discovery_catalog;
    let Some(listing) = catalog
        .list_connector_plugins(None)
        .await
        .map_err(|error| error.to_string())?
        .providers
        .into_iter()
        .find(|provider| provider.id == key)
    else {
        return Ok(Done::NotInCatalog);
    };
    let plugin = catalog
        .connector_plugin(key, None)
        .await
        .map_err(|error| error.to_string())?
        .plugin;
    let model = starter_server(plugin, listing.description, listing.icon);
    match save_server(state, model, true, SaveOrigin::StarterSeed).await {
        Ok(_) => Ok(Done::Installed),
        Err(AuthError::DbConflict) => Ok(Done::Withdrawn),
        Err(error) => Err(format!("{error:?}")),
    }
}

fn starter_server(
    plugin: Value,
    description: Option<String>,
    icon: Option<String>,
) -> mcp_servers::ActiveModel {
    let now = Utc::now();
    mcp_servers::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set(plugin["name"].as_str().unwrap_or_default().to_owned()),
        description: Set(description),
        icon: Set(icon.filter(|icon| !icon.is_empty())),
        transport_type: Set(McpTransportType::Http),
        url: Set(plugin["base_url"].as_str().map(str::to_owned)),
        connection_config: Set(native_connection_config(plugin)),
        client_id: Set(None),
        client_secret: Set(None),
        enabled: Set(true),
        status: Set(Some("disconnected".into())),
        status_message: Set(None),
        tool_count: Set(0),
        default_access: Set(McpDefaultAccess::AllUsers),
        last_connected_at: Set(None),
        last_synced_at: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
}

fn native_connection_config(manifest: Value) -> Value {
    let oauth2 = manifest["auth"] == "oauth2";
    let mut config = json!({"connector_plugin": {"manifest": manifest, "configuration": {}}});
    if oauth2 {
        config["oauth_broker"] = json!({});
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_oauth_plugin_is_installed_through_the_broker_like_the_admin_ui_does() {
        let config = native_connection_config(json!({"id": "google-basic", "auth": "oauth2"}));
        assert_eq!(plugin_id(&config), Some("google-basic"));
        assert_eq!(config["oauth_broker"], json!({}));
        assert_eq!(config["connector_plugin"]["configuration"], json!({}));
    }

    #[test]
    fn a_plugin_without_oauth_has_no_broker() {
        let config = native_connection_config(json!({"id": "x", "auth": "none"}));
        assert!(config.get("oauth_broker").is_none());
    }
}

#[cfg(test)]
mod db_tests {
    use std::time::Duration;

    use sea_orm::{ConnectionTrait, Database, DatabaseConnection, TransactionTrait};

    use super::*;
    use crate::{services::department_helpers::tests::security_test_settings, state::AppState};

    async fn state() -> (DatabaseConnection, SharedState) {
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let state = AppState::for_tests(db.clone(), security_test_settings(url));
        (db, state)
    }

    fn queued_server(key: &str) -> mcp_servers::ActiveModel {
        let mut plugin: Value =
            serde_json::from_str(include_str!("../../connector-plugin/example.json")).unwrap();
        plugin["id"] = json!(key);
        plugin["auth"] = json!("none");
        let mut server = starter_server(plugin, None, None);
        server.enabled = Set(false);
        server
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn an_install_commits_only_together_with_its_queue_completion() {
        let (db, state) = state().await;
        let key = format!("starter-test-{}", &Uuid::new_v4().simple().to_string()[..8]);
        db.execute_unprepared(&format!(
            r#"INSERT INTO pending_starter_connectors ("pluginId") VALUES ('{key}')"#
        ))
        .await
        .expect("queued job");
        let server = queued_server(&key);
        let server_id = server.id.clone().unwrap();

        let holder = db.begin().await.expect("holder");
        holder
            .execute_unprepared(&format!(
                r#"SELECT 1 FROM pending_starter_connectors WHERE "pluginId" = '{key}' FOR UPDATE"#
            ))
            .await
            .expect("lock the queued job");
        let install = tokio::spawn({
            let state = state.clone();
            async move {
                save_server(&state, server, true, SaveOrigin::StarterSeed)
                    .await
                    .map(drop)
            }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let visible_while_queued = mcp_servers::Entity::find_by_id(server_id)
            .one(&db)
            .await
            .unwrap()
            .is_some();
        holder.rollback().await.expect("release");
        let installed = install.await.unwrap();
        let still_queued = pending_starter_connectors::Entity::find_by_id(key.clone())
            .one(&db)
            .await
            .unwrap()
            .is_some();
        let installed_now = mcp_servers::Entity::find_by_id(server_id)
            .one(&db)
            .await
            .unwrap()
            .is_some();
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_server_tools WHERE "serverId" = '{server_id}';
               DELETE FROM mcp_tools WHERE "serverId" = '{server_id}';
               DELETE FROM mcp_servers WHERE id = '{server_id}';
               DELETE FROM auth_audit_events WHERE payload ->> 'server_id' = '{server_id}';
               DELETE FROM pending_starter_connectors WHERE "pluginId" = '{key}';"#
        ))
        .await
        .expect("cleanup");
        assert!(installed.is_ok(), "{installed:?}");
        assert!(
            !visible_while_queued,
            "the install must not commit before its queued job is completed"
        );
        assert!(installed_now);
        assert!(!still_queued);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_seed_resumed_after_an_admin_install_and_removal_installs_nothing() {
        let (db, state) = state().await;
        let key = format!("starter-test-{}", &Uuid::new_v4().simple().to_string()[..8]);
        db.execute_unprepared(&format!(
            r#"INSERT INTO pending_starter_connectors ("pluginId") VALUES ('{key}')"#
        ))
        .await
        .expect("queued job");
        // The worker has read the job and is fetching the catalog; meanwhile an admin adds the
        // connector and removes it again.
        let seeded = queued_server(&key);
        let seeded_id = seeded.id.clone().unwrap();
        let admin = SaveOrigin::Admin(Uuid::new_v4());
        let admin_install = save_server(&state, queued_server(&key), true, admin)
            .await
            .expect("admin install");
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_server_tools WHERE "serverId" = '{0}';
               DELETE FROM mcp_tools WHERE "serverId" = '{0}';
               DELETE FROM mcp_servers WHERE id = '{0}';"#,
            admin_install.id
        ))
        .await
        .expect("admin removal");

        let resumed = save_server(&state, seeded, true, SaveOrigin::StarterSeed).await;
        let reinstalled = mcp_servers::Entity::find_by_id(seeded_id)
            .one(&db)
            .await
            .unwrap()
            .is_some();
        db.execute_unprepared(&format!(
            r#"DELETE FROM mcp_server_tools WHERE "serverId" = '{seeded_id}';
               DELETE FROM mcp_tools WHERE "serverId" = '{seeded_id}';
               DELETE FROM mcp_servers WHERE id = '{seeded_id}';
               DELETE FROM auth_audit_events WHERE payload ->> 'server_id' IN ('{seeded_id}', '{}');
               DELETE FROM pending_starter_connectors WHERE "pluginId" = '{key}';"#,
            admin_install.id
        ))
        .await
        .expect("cleanup");
        assert!(matches!(resumed, Err(AuthError::DbConflict)), "{resumed:?}");
        assert!(!reinstalled, "the removed connector must not come back");
    }
}
