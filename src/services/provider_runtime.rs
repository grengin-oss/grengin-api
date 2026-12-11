// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::services::grengin_engine::GrenginEngine;
use std::{collections::BTreeMap, sync::Arc};

use llm_plugin::{
    DeclarativeProvider, ProviderError, ProviderId, ProviderManifestV1, ProviderPlugin,
    ProviderRuntimeConfig,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use thiserror::Error;

use crate::{
    auth::encryption::decrypt_key,
    models::ai_engines::{self, PluginConfig},
    services::{discovery_catalog::DiscoveryCatalog, provider_manifests},
    state::AppState,
};

#[derive(Debug, Error)]
pub enum ProviderLoadError {
    #[error("database operation failed")]
    Database,
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error("provider credential could not be decrypted")]
    CredentialDecryption,
    #[error("no plugin manifest is available for this AI engine")]
    ManifestUnavailable,
}

pub fn parse_plugin_config(value: &serde_json::Value) -> Result<PluginConfig, ProviderLoadError> {
    serde_json::from_value(value.clone()).map_err(|error| {
        ProviderError::InvalidManifest(format!("plugin_config is invalid: {error}")).into()
    })
}

pub fn parse_manifest(config: &PluginConfig) -> Result<ProviderManifestV1, ProviderLoadError> {
    if !config.configuration.is_object() {
        return Err(ProviderError::InvalidManifest(
            "plugin_config.configuration must be an object".to_string(),
        )
        .into());
    }
    let manifest_bytes = serde_json::to_vec(&config.manifest).map_err(|error| {
        ProviderError::InvalidManifest(format!("manifest serialization failed: {error}"))
    })?;
    let manifest = ProviderManifestV1::from_json(&manifest_bytes)?;
    if manifest.credentials.len() > 1 {
        return Err(ProviderError::InvalidManifest(
            "plugin manifest v1 supports at most one credential in AI engines".to_string(),
        )
        .into());
    }
    Ok(manifest)
}

fn manifest_value(manifest: &ProviderManifestV1) -> Result<serde_json::Value, ProviderLoadError> {
    serde_json::to_value(manifest).map_err(|error| {
        ProviderError::InvalidManifest(format!("manifest serialization failed: {error}")).into()
    })
}

// Ok(None) means the engine has no compiled-in manifest and must come from the
// provider catalog; only the four originally hardcoded engines are embedded.
pub fn embedded_plugin_config(engine_key: &str) -> Result<Option<PluginConfig>, ProviderLoadError> {
    let bytes = match engine_key {
        "anthropic" => {
            include_bytes!("../../llm-plugin/examples/anthropic.provider.json").as_slice()
        }
        "openai" | "mistral" | "gemini" => {
            include_bytes!("../../llm-plugin/examples/openai-compatible.provider.json").as_slice()
        }
        _ => return Ok(None),
    };
    let mut manifest = ProviderManifestV1::from_json(bytes)?;
    let chat_overlay = match engine_key {
        "openai" => {
            Some(include_bytes!("../../llm-plugin/examples/openai.provider.json").as_slice())
        }
        "mistral" => {
            Some(include_bytes!("../../llm-plugin/examples/mistral.provider.json").as_slice())
        }
        "gemini" => {
            Some(include_bytes!("../../llm-plugin/examples/gemini.provider.json").as_slice())
        }
        _ => None,
    };
    if let Some(bytes) = chat_overlay {
        let overlay = ProviderManifestV1::from_json(bytes)?;
        manifest.version = overlay.version;
        let chat_capabilities = overlay.capabilities.chat;
        manifest.capabilities.chat = chat_capabilities.clone();
        if let Some(default_capabilities) = manifest
            .operations
            .list_models
            .as_mut()
            .and_then(|operation| operation.response.default_capabilities.as_mut())
        {
            default_capabilities.chat = chat_capabilities;
        }
        manifest.mappings.extend(overlay.mappings);
        manifest.operations.chat_stream = overlay.operations.chat_stream;
    }
    match engine_key {
        "openai" => {
            manifest.id = "openai".to_string();
            manifest.name = "OpenAI".to_string();
        }
        "anthropic" => {}
        "mistral" => {
            manifest.id = "mistral".to_string();
            manifest.name = "Mistral AI".to_string();
            manifest.base_url = "https://api.mistral.ai/v1/".to_string();
            manifest.capabilities.image_generation = false;
            manifest.operations.image_generation = None;
            manifest.operations.image_edit = None;
        }
        "gemini" => {
            manifest.id = "gemini".to_string();
            manifest.name = "Google Gemini".to_string();
            manifest.base_url = "https://generativelanguage.googleapis.com/v1beta/".to_string();
            let embeddings = manifest.operations.embeddings.as_mut().ok_or_else(|| {
                ProviderError::InvalidManifest(
                    "OpenAI-compatible manifest has no embedding operation".to_string(),
                )
            })?;
            embeddings.request.path = "openai/embeddings".to_string();
            let models = manifest.operations.list_models.as_mut().ok_or_else(|| {
                ProviderError::InvalidManifest(
                    "OpenAI-compatible manifest has no model-list operation".to_string(),
                )
            })?;
            models.request.path = "openai/models".to_string();

            let image_manifest = ProviderManifestV1::from_json(include_bytes!(
                "../../llm-plugin/examples/gemini-image.provider.json"
            ))?;
            manifest.capabilities.image_generation = true;
            manifest.mappings.extend(image_manifest.mappings);
            manifest.operations.image_generation = image_manifest.operations.image_generation;
            manifest.operations.image_edit = image_manifest.operations.image_edit;
            manifest.models.extend(image_manifest.models);
        }
        _ => unreachable!(),
    }
    Ok(Some(PluginConfig {
        manifest: manifest_value(&manifest)?,
        configuration: serde_json::json!({}),
        base_url_override: None,
        allow_insecure_http: false,
        allow_private_network: false,
    }))
}

fn with_engine_base_url(mut config: PluginConfig, engine: &ai_engines::Model) -> PluginConfig {
    if let Some(base_url) = engine.base_url_override.clone() {
        config.base_url_override = Some(base_url);
    }
    config
}

pub async fn plugin_config_for(
    req_client: &reqwest::Client,
    engine: &ai_engines::Model,
) -> Result<PluginConfig, ProviderLoadError> {
    if let Some(value) = engine.plugin_config.as_ref() {
        return parse_plugin_config(value);
    }
    if let Some(config) = embedded_plugin_config(&engine.engine_key)? {
        return Ok(with_engine_base_url(config, engine));
    }
    provider_manifests::catalog_plugin_config(req_client, &engine.engine_key)
        .await
        .map(|config| with_engine_base_url(config, engine))
        .map_err(|error| {
            eprintln!(
                "catalog manifest for AI engine {} was not loaded: {error}",
                engine.engine_key
            );
            ProviderLoadError::ManifestUnavailable
        })
}

pub fn compile_provider(
    config: PluginConfig,
    engine_key: &str,
    api_key: Option<String>,
) -> Result<DeclarativeProvider, ProviderLoadError> {
    let manifest = parse_manifest(&config)?;
    if manifest.id != engine_key {
        return Err(ProviderError::InvalidManifest(
            "manifest id must match the AI engine key".to_string(),
        )
        .into());
    }
    let mut credentials = BTreeMap::new();
    if let (Some(definition), Some(value)) = (manifest.credentials.first(), api_key) {
        credentials.insert(definition.id.clone(), value);
    }
    DeclarativeProvider::new(
        manifest,
        ProviderRuntimeConfig {
            base_url_override: config.base_url_override,
            configuration: config.configuration,
            credentials,
            allow_insecure_http: config.allow_insecure_http,
            allow_private_network: config.allow_private_network,
            ..Default::default()
        },
    )
    .map_err(ProviderLoadError::from)
}

pub async fn build_provider(
    state: &AppState,
    engine: &ai_engines::Model,
) -> Result<Arc<dyn ProviderPlugin>, ProviderLoadError> {
    let config = if GrenginEngine::is_catalog(engine) {
        let package = state
            .discovery_catalog
            .ai_provider(GrenginEngine::KEY, None)
            .await
            .map_err(|_| ProviderLoadError::ManifestUnavailable)?;
        catalog_config(package.plugin)
    } else {
        plugin_config_for(&state.req_client, engine).await?
    };
    let api_key = engine
        .api_key
        .as_ref()
        .map(|encrypted_value| {
            decrypt_key(&state.settings.auth.app_key, encrypted_value)
                .map_err(|_| ProviderLoadError::CredentialDecryption)
        })
        .transpose()?;
    compile_engine(
        config,
        &engine.engine_key,
        api_key,
        engine
            .plugin_config
            .is_none()
            .then_some(&state.discovery_catalog),
    )
}

pub fn catalog_config(manifest: serde_json::Value) -> PluginConfig {
    PluginConfig {
        manifest,
        configuration: serde_json::json!({}),
        base_url_override: None,
        allow_insecure_http: false,
        allow_private_network: false,
    }
}

pub fn compile_engine(
    config: PluginConfig,
    engine_key: &str,
    api_key: Option<String>,
    catalog: Option<&DiscoveryCatalog>,
) -> Result<Arc<dyn ProviderPlugin>, ProviderLoadError> {
    if let Some(catalog) = catalog
        && GrenginEngine::is_key(engine_key)
    {
        let manifest = parse_manifest(&config)?;
        if manifest.id != engine_key || api_key.is_some() {
            return Err(
                ProviderError::Configuration("Grengin requires workspace identity".into()).into(),
            );
        }
        return Ok(Arc::new(super::grengin_provider::GrenginProvider::new(
            &manifest,
            catalog.clone(),
        )?));
    }
    let provider = compile_provider(config, engine_key, api_key)?;
    Ok(Arc::new(if catalog.is_none() {
        provider.with_declared_models()
    } else {
        provider
    }))
}

pub fn provider_plugin_version(engine: &ai_engines::Model) -> Option<String> {
    let config = match engine.plugin_config.as_ref() {
        Some(value) => parse_plugin_config(value).ok()?,
        None => match embedded_plugin_config(&engine.engine_key).ok()? {
            Some(config) => config,
            None => provider_manifests::cached_plugin_config(&engine.engine_key)?,
        },
    };
    parse_manifest(&config)
        .ok()
        .map(|manifest| manifest.version)
}

pub async fn register_provider(
    state: &AppState,
    engine: &ai_engines::Model,
) -> Result<(), ProviderLoadError> {
    let provider = build_provider(state, engine).await?;
    state.provider_registry.register(provider).await;
    Ok(())
}

pub async fn unregister_provider(state: &AppState, engine_key: &str) {
    state
        .provider_registry
        .remove(&ProviderId::new(engine_key))
        .await;
}

pub async fn load_enabled_providers(state: &AppState) -> Result<(), ProviderLoadError> {
    let engines = ai_engines::Entity::find()
        .filter(ai_engines::Column::IsEnabled.eq(true))
        .all(&state.database)
        .await
        .map_err(|_| ProviderLoadError::Database)?;
    let catalog_keys: Vec<String> = engines
        .iter()
        .filter(|engine| {
            engine.plugin_config.is_none() && !GrenginEngine::is_key(&engine.engine_key)
        })
        .map(|engine| engine.engine_key.clone())
        .collect();
    provider_manifests::prefetch(&state.req_client, &catalog_keys).await;
    for engine in engines {
        if let Err(error) = register_provider(state, &engine).await {
            eprintln!(
                "custom AI engine {} was not loaded: {}",
                engine.engine_key,
                error_class(&error)
            );
        }
    }
    Ok(())
}

fn error_class(error: &ProviderLoadError) -> &'static str {
    match error {
        ProviderLoadError::Database => "database",
        ProviderLoadError::CredentialDecryption => "credential_decryption",
        ProviderLoadError::ManifestUnavailable => "manifest_unavailable",
        ProviderLoadError::Provider(_) => "provider_configuration",
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use llm_plugin::{ProviderError, ProviderPlugin};
    use uuid::Uuid;

    use super::*;

    fn test_engine(
        engine_key: &str,
        plugin_config: Option<serde_json::Value>,
    ) -> ai_engines::Model {
        let now = Utc::now();
        ai_engines::Model {
            id: Uuid::new_v4(),
            display_name: engine_key.to_string(),
            is_enabled: true,
            engine_key: engine_key.to_string(),
            api_key_status: ai_engines::ApiKeyStatus::NotValidated,
            api_key: None,
            whitelist_models: Vec::new(),
            default_model: "<empty>".to_string(),
            default_image_gen_model: None,
            plugin_config,
            base_url_override: None,
            api_key_validated_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn all_embedded_providers_compile_through_the_declarative_runtime() {
        for (engine_key, version) in [
            ("openai", "1.1"),
            ("anthropic", "1.1"),
            ("mistral", "1.1"),
            ("gemini", "1.2"),
        ] {
            let config = embedded_plugin_config(engine_key)
                .expect("embedded manifest")
                .expect("engine is embedded");
            let manifest = parse_manifest(&config).expect("embedded manifest parses");
            assert_eq!(manifest.version, version);
            let provider = compile_provider(config, engine_key, Some("test-key".to_string()))
                .expect("compiled provider");
            assert_eq!(provider.descriptor().id.as_str(), engine_key);
            assert_eq!(provider.descriptor().version, version);
        }
    }

    #[tokio::test]
    async fn engine_base_url_override_reaches_the_runtime_for_catalog_engines_only() {
        let client = reqwest::Client::new();
        let mut engine = test_engine("openai", None);
        engine.base_url_override =
            Some("https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1/".to_string());
        let config = plugin_config_for(&client, &engine).await.expect("config");
        assert_eq!(
            config.base_url_override.as_deref(),
            Some("https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1/")
        );
        compile_provider(config, "openai", Some("test-key".to_string()))
            .expect("override compiles");

        let mut stored = embedded_plugin_config("openai")
            .expect("embedded manifest")
            .expect("engine is embedded");
        stored.base_url_override = Some("https://custom.example.com/v1/".to_string());
        let mut custom = test_engine("openai", Some(serde_json::to_value(stored).unwrap()));
        custom.base_url_override = Some("https://ignored.example.com/".to_string());
        let config = plugin_config_for(&client, &custom).await.expect("config");
        assert_eq!(
            config.base_url_override.as_deref(),
            Some("https://custom.example.com/v1/")
        );
    }

    #[test]
    fn resolves_active_versions_for_builtin_and_custom_engines() {
        for (engine_key, version) in [
            ("openai", "1.1"),
            ("anthropic", "1.1"),
            ("mistral", "1.1"),
            ("gemini", "1.2"),
        ] {
            assert_eq!(
                provider_plugin_version(&test_engine(engine_key, None)).as_deref(),
                Some(version)
            );
        }

        let mut config = embedded_plugin_config("openai")
            .expect("embedded manifest")
            .expect("engine is embedded");
        config.manifest["id"] = serde_json::json!("custom-provider");
        config.manifest["version"] = serde_json::json!("2.1");
        let stored_config = serde_json::to_value(config).expect("serializable plugin config");
        assert_eq!(
            provider_plugin_version(&test_engine("custom-provider", Some(stored_config)))
                .as_deref(),
            Some("2.1")
        );
    }

    #[test]
    fn embedded_gemini_keeps_the_native_json_schema_tool_contract() {
        let config = embedded_plugin_config("gemini")
            .expect("embedded manifest")
            .expect("engine is embedded");
        let declaration = &config.manifest["mappings"]["gemini_function_tool"]["function_declarations"]
            ["$array"][0];
        assert_eq!(config.manifest["version"], "1.2");
        assert_eq!(
            declaration["parametersJsonSchema"],
            serde_json::json!({"$get": "item.parameters"})
        );
        assert!(declaration.get("parameters").is_none());
    }

    #[test]
    fn manifest_id_must_match_the_ai_engine_key() {
        let error = match compile_provider(
            embedded_plugin_config("openai")
                .expect("embedded manifest")
                .expect("engine is embedded"),
            "different-engine",
            Some("test-key".to_string()),
        ) {
            Ok(_) => panic!("mismatched id must fail"),
            Err(error) => error,
        };
        assert!(matches!(
            error,
            ProviderLoadError::Provider(ProviderError::InvalidManifest(_))
        ));
    }

    #[test]
    fn v1_ai_engine_rejects_multiple_credentials() {
        let mut config = embedded_plugin_config("openai")
            .expect("embedded manifest")
            .expect("engine is embedded");
        config
            .manifest
            .get_mut("credentials")
            .and_then(serde_json::Value::as_array_mut)
            .expect("credential array")
            .push(serde_json::json!({
                "id": "second_key",
                "type": "secret",
                "required": false
            }));
        let error = parse_manifest(&config).expect_err("multiple credentials must fail");
        assert!(matches!(
            error,
            ProviderLoadError::Provider(ProviderError::InvalidManifest(_))
        ));
    }
}
