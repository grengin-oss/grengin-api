// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use chrono::Utc;
use sea_orm::{ActiveValue::Set, EntityTrait, ModelTrait};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    models::{
        mcp_servers::{self, McpDefaultAccess, McpTransportType},
        pending_starter_connectors,
    },
    services::{discovery_catalog::DiscoveryError, mcp_plugin_helpers::save_server},
    state::SharedState,
};

const FIRST_RETRY: Duration = Duration::from_secs(60);
const LONGEST_RETRY: Duration = Duration::from_secs(3600);

#[derive(Debug, PartialEq, Eq)]
enum Seeding {
    Finished,
    Retry,
}

enum InstallError {
    NotInCatalog,
    Failed(String),
}

// A new workspace's migration queues the starter connectors; each row is deleted once its connector
// is installed, so retries survive restarts and the first sign-in, and an admin's later removal sticks.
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
            Ok(())
        } else {
            install(state, &key).await
        };
        match result {
            Ok(()) | Err(InstallError::NotInCatalog) => {
                if row.delete(&state.database).await.is_err() {
                    outcome = Seeding::Retry;
                }
            }
            Err(InstallError::Failed(error)) => {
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

async fn install(state: &SharedState, key: &str) -> Result<(), InstallError> {
    let catalog = &state.discovery_catalog;
    let plugin = catalog
        .connector_plugin(key, None)
        .await
        .map_err(|error| match error {
            DiscoveryError::NotFound => InstallError::NotInCatalog,
            error => InstallError::Failed(error.to_string()),
        })?
        .plugin;
    let listing = catalog
        .list_connector_plugins(None)
        .await
        .map_err(|error| InstallError::Failed(error.to_string()))?
        .providers
        .into_iter()
        .find(|provider| provider.id == key);
    let now = Utc::now();
    let model = mcp_servers::ActiveModel {
        id: Set(Uuid::new_v4()),
        name: Set(plugin["name"].as_str().unwrap_or(key).to_owned()),
        description: Set(listing.as_ref().and_then(|entry| entry.description.clone())),
        icon: Set(listing
            .and_then(|entry| entry.icon)
            .filter(|icon| !icon.is_empty())),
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
    };
    save_server(state, model, true, None)
        .await
        .map(drop)
        .map_err(|error| InstallError::Failed(format!("{error:?}")))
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
