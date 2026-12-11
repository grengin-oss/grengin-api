// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::models::ai_engines;

/// The Grengin gateway engine: one `grengin` row, configured from the catalog and funded by the
/// workspace identity. A row with its own plugin config is a custom engine that reuses the key.
pub struct GrenginEngine;

impl GrenginEngine {
    pub const KEY: &'static str = "grengin";
    pub const NAME: &'static str = "Grengin";

    pub fn is_key(key: &str) -> bool {
        key.eq_ignore_ascii_case(Self::KEY)
    }

    // Install never stores a key for this row and updates reject one, so no API key is part of it.
    pub fn is_catalog(engine: &ai_engines::Model) -> bool {
        Self::is_key(&engine.engine_key)
            && engine.plugin_config.is_none()
            && engine.api_key.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use uuid::Uuid;

    fn engine(key: &str, plugin_config: bool, api_key: bool) -> ai_engines::Model {
        serde_json::from_value(serde_json::json!({
            "id": Uuid::new_v4(), "displayName": "x", "engineKey": key, "isEnabled": true,
            "apiKeyStatus": "not_configured", "apiKey": api_key.then_some("sealed"),
            "apiKeyValidatedAt": null, "pluginConfig": plugin_config.then(|| serde_json::json!({})),
            "whitelistModels": [], "defaultModel": "", "defaultImageGenModel": null,
            "createdAt": Utc::now(), "updatedAt": Utc::now()
        }))
        .unwrap()
    }

    #[test]
    fn only_the_catalog_row_without_its_own_config_or_key_is_the_gateway() {
        assert!(GrenginEngine::is_key("Grengin"));
        assert!(!GrenginEngine::is_key("openai"));
        assert!(GrenginEngine::is_catalog(&engine("grengin", false, false)));
        assert!(!GrenginEngine::is_catalog(&engine("grengin", true, false)));
        assert!(!GrenginEngine::is_catalog(&engine("grengin", false, true)));
        assert!(!GrenginEngine::is_catalog(&engine("openai", false, false)));
    }
}
