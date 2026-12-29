// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::error::AuthError,
    dto::{
        admin_ai::{AIEngineModels, ModelDiscovery},
        models::{ModelInfo, ProviderInfo},
    },
    models::ai_engines,
    services::{
        ai_plugin::discover_custom_engine_models,
        grengin_engine::GrenginEngine,
        model_picker::{PickerMetadata, localize_models},
        models_cache::load_models_cache,
        provider_models::{ai_model_from_info, is_chat_selectable_model, to_model_info},
        provider_runtime::build_provider,
    },
    state::SharedState,
};
use std::time::Duration;
use tokio::time::timeout;

const CATALOG_WAIT: Duration = Duration::from_secs(3);

/// Describes an engine's models to admins with the same metadata people see in `GET /models`.
pub struct EngineModelView {
    picker: PickerMetadata,
    catalog: Vec<ProviderInfo>,
    locale: Option<String>,
}

impl EngineModelView {
    // Without a catalog, an engine's own models are still listed, only less described. The wait
    // is short so a server that can't reach the catalog doesn't hold up its own engine.
    pub async fn load(state: &SharedState, locale: Option<String>) -> Self {
        let load = timeout(CATALOG_WAIT, load_models_cache(&state.req_client)).await;
        let (picker, catalog) = match load {
            Ok(Ok(cache)) => (cache.picker, cache.providers),
            Ok(Err(error)) => {
                eprintln!("providers cache error: {error}");
                (PickerMetadata::built_in(), Vec::new())
            }
            Err(_) => (PickerMetadata::built_in(), Vec::new()),
        };
        Self {
            picker,
            catalog,
            locale,
        }
    }

    #[cfg(test)]
    pub fn built_in(catalog: Vec<ProviderInfo>, locale: Option<String>) -> Self {
        Self {
            picker: PickerMetadata::built_in(),
            catalog,
            locale,
        }
    }

    pub fn describe(
        &self,
        engine: &ai_engines::Model,
        models: Vec<ModelInfo>,
        discovery: Option<ModelDiscovery>,
    ) -> AIEngineModels {
        let mut models = models
            .into_iter()
            .filter(is_chat_selectable_model)
            .map(|model| self.picker.enrich_plugin_model(model, &self.catalog))
            .collect::<Vec<_>>();
        localize_models(&mut models, self.locale.as_deref());
        AIEngineModels {
            models: models
                .into_iter()
                .map(|model| {
                    let is_whitelisted = engine
                        .whitelist_models
                        .iter()
                        .any(|id| id == &model.key || id == &model.name);
                    ai_model_from_info(model, is_whitelisted)
                })
                .collect(),
            specialties: self.picker.specialties(),
            price_tiers: self.picker.price_tiers(),
            discovery,
        }
    }
}

pub async fn engine_models(
    state: &SharedState,
    engine: &ai_engines::Model,
    locale: Option<String>,
) -> Result<AIEngineModels, AuthError> {
    if engine.plugin_config.is_some() {
        let (view, (models, discovery)) = tokio::join!(
            EngineModelView::load(state, locale),
            discover_custom_engine_models(state, engine)
        );
        return Ok(view.describe(engine, models, Some(discovery)));
    }
    if GrenginEngine::is_catalog(engine) {
        let unavailable = AuthError::ServiceTemporarilyUnavailable;
        let Ok(provider) = build_provider(state, engine).await else {
            return Err(unavailable);
        };
        let Some(source) = provider.models() else {
            return Err(unavailable);
        };
        let Ok(models) = source.list_models().await else {
            return Err(unavailable);
        };
        let models = models
            .into_iter()
            .map(|model| to_model_info(&engine.engine_key, model))
            .collect();
        let view = EngineModelView::load(state, locale).await;
        return Ok(view.describe(engine, models, None));
    }
    let cache = load_models_cache(&state.req_client)
        .await
        .map_err(|error| {
            eprintln!("providers cache error: {error}");
            AuthError::DbTimeout
        })?;
    let models = cache
        .providers
        .iter()
        .filter(|provider| provider.key == engine.engine_key)
        .flat_map(|provider| provider.models.clone())
        .collect();
    let view = EngineModelView {
        picker: cache.picker,
        catalog: cache.providers,
        locale,
    };
    Ok(view.describe(engine, models, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ai_engines::ApiKeyStatus;
    use llm_plugin::{
        ChatCapabilities, ModelId, ProviderCapabilities, ProviderModel, ProviderModelType,
    };
    use serde_json::{Value, json};

    fn engine(key: &str, whitelist: &[&str]) -> ai_engines::Model {
        let now = chrono::Utc::now();
        ai_engines::Model {
            id: uuid::Uuid::new_v4(),
            display_name: key.into(),
            is_enabled: false,
            engine_key: key.into(),
            api_key_status: ApiKeyStatus::NotValidated,
            api_key: None,
            whitelist_models: whitelist.iter().map(|id| id.to_string()).collect(),
            default_model: "<empty>".into(),
            default_image_gen_model: None,
            plugin_config: None,
            base_url_override: None,
            api_key_validated_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn model(engine: &str, id: &str, model_type: ProviderModelType, metadata: Value) -> ModelInfo {
        let chat = ChatCapabilities {
            streaming: true,
            tools: true,
            vision: true,
            ..Default::default()
        };
        to_model_info(
            engine,
            ProviderModel {
                id: ModelId::new(id),
                name: id.into(),
                model_type,
                capabilities: ProviderCapabilities {
                    chat: Some(chat),
                    ..Default::default()
                },
                metadata,
            },
        )
    }

    fn described() -> Value {
        json!({"specialty": "reasoning", "summary": {"en": "Thinks hard", "fr": "Réfléchit"},
            "recommended": true, "comment": "Preview", "inputTokenRate": 1.25, "outputTokenRate": 10.0,
            "maxInputTokens": 1000, "maxOutputTokens": 100, "supportsVideo": true})
    }

    fn catalog() -> Vec<ProviderInfo> {
        vec![ProviderInfo {
            key: "gemini".into(),
            name: "Gemini".into(),
            icon: String::new(),
            icon_dark: String::new(),
            status: "active".into(),
            models: vec![
                model(
                    "gemini",
                    "pro",
                    ProviderModelType::TextGenerator,
                    described(),
                ),
                model(
                    "gemini",
                    "flash",
                    ProviderModelType::TextGenerator,
                    json!({}),
                ),
                model(
                    "gemini",
                    "embed",
                    ProviderModelType::TextEmbedder,
                    json!({}),
                ),
            ],
        }]
    }

    #[test]
    fn models_that_are_not_enabled_are_described_like_the_picker() {
        let view = EngineModelView::built_in(catalog(), Some("fr-CA".into()));
        let models = catalog().remove(0).models;
        let listed = view.describe(&engine("gemini", &["flash"]), models, None);
        assert_eq!(listed.models.len(), 2, "embedding models stay out");
        assert!(!listed.specialties.is_empty() && !listed.price_tiers.is_empty());

        let (pro, flash) = (&listed.models[0], &listed.models[1]);
        assert!(!pro.is_whitelisted && flash.is_whitelisted);
        assert_eq!(pro.specialty, "reasoning");
        assert_eq!(pro.summary.as_deref(), Some("Réfléchit"));
        assert!(pro.price_tier.is_some() && pro.recommended && pro.capabilities.video);
        assert!(!flash.capabilities.video && flash.summary.is_none());
    }

    #[test]
    fn a_gateway_model_borrows_its_upstream_description_but_not_video() {
        let view = EngineModelView::built_in(catalog(), None);
        let models = vec![model(
            "grengin",
            "gemini/pro",
            ProviderModelType::TextGenerator,
            json!({}),
        )];
        let listed = view.describe(&engine("grengin", &[]), models, None);
        assert_eq!(listed.models[0].specialty, "reasoning");
        assert_eq!(listed.models[0].summary.as_deref(), Some("Thinks hard"));
        assert!(!listed.models[0].capabilities.video);
    }

    #[test]
    fn every_field_of_the_models_endpoint_reaches_the_admin_endpoint() {
        let view = EngineModelView::built_in(catalog(), None);
        let info = catalog().remove(0).models.remove(0);
        let picker = serde_json::to_value(&info).unwrap();
        let listed = view.describe(&engine("gemini", &[]), vec![info], None);
        let admin = serde_json::to_value(&listed.models[0]).unwrap();
        for (field, value) in picker.as_object().unwrap() {
            let found = match field.as_str() {
                "engine" => continue,
                "key" => &admin["model_id"],
                "name" => &admin["display_name"],
                "supports_tools" => &admin["capabilities"]["function_calling"],
                field => match field.strip_prefix("supports_") {
                    Some(capability) => &admin["capabilities"][capability],
                    None => &admin[field],
                },
            };
            assert_eq!(found, value, "{field}");
        }
    }
}
