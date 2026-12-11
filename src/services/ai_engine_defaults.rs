// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use llm_plugin::{ProviderManifestV1, ProviderModelType};
use std::collections::HashSet;

use crate::{
    dto::models::{ModelInfo, ModelType, ProviderInfo},
    services::models_cache::{catalog_default_model, load_models_cache},
};

/// What a new Grengin gateway engine starts with: every routed provider's catalog default (always
/// mid-range) and its starter image model. Providers go in key order, so the first of each kind
/// becomes the engine default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewayStarter {
    pub models: Vec<String>,
    pub default_model: String,
    pub default_image_gen_model: Option<String>,
}

impl GatewayStarter {
    pub async fn load(req_client: &reqwest::Client, offered: impl Fn(&str) -> bool) -> Self {
        match load_models_cache(req_client).await {
            Ok(cache) => Self::from_catalog(&cache.providers, offered),
            Err(error) => {
                eprintln!("Grengin starter models unavailable, catalog not loaded: {error}");
                Self::default()
            }
        }
    }

    // `offered` takes a gateway id, `provider/model`.
    pub fn from_catalog(providers: &[ProviderInfo], offered: impl Fn(&str) -> bool) -> Self {
        let mut providers = providers.iter().collect::<Vec<_>>();
        providers.sort_by(|a, b| a.key.cmp(&b.key));
        let pick = |model_type: ModelType, marked: fn(&ModelInfo) -> bool| {
            providers
                .iter()
                .filter_map(|provider| {
                    provider
                        .models
                        .iter()
                        .find(|model| model.model_type == model_type && marked(model))
                        .map(|model| format!("{}/{}", provider.key.to_ascii_lowercase(), model.key))
                })
                .filter(|id| offered(id))
                .collect::<Vec<_>>()
        };
        let text = pick(ModelType::TextGenerator, |model| model.r#default);
        let image = pick(ModelType::ImageGenerator, |model| model.starter);
        Self {
            default_model: text.first().cloned().unwrap_or_default(),
            default_image_gen_model: image.first().cloned(),
            models: text.into_iter().chain(image).collect(),
        }
    }
}

pub async fn catalog_starter_models(
    req_client: &reqwest::Client,
    manifest: &ProviderManifestV1,
) -> Vec<String> {
    let preferred = catalog_default_model(req_client, &manifest.id).await;
    starter_models(manifest, preferred.as_deref())
}

// The catalog default leads the list (it becomes the engine default), then the newest models.
pub fn starter_models(manifest: &ProviderManifestV1, preferred: Option<&str>) -> Vec<String> {
    let mut models = manifest
        .models
        .iter()
        .filter(|model| {
            model.model_type != ProviderModelType::TextEmbedder
                && model
                    .metadata
                    .get("deprecated")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true)
                && !matches!(
                    model
                        .metadata
                        .get("status")
                        .and_then(serde_json::Value::as_str),
                    Some("deprecated" | "retired" | "inactive")
                )
        })
        .collect::<Vec<_>>();
    let date = |value: &serde_json::Value| {
        value
            .get("launchDate")
            .and_then(serde_json::Value::as_str)
            .and_then(|value| chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok())
    };
    models.sort_by(|a, b| {
        date(&b.metadata)
            .cmp(&date(&a.metadata))
            .then_with(|| a.id.cmp(&b.id))
    });
    let image = models
        .iter()
        .find(|model| model.model_type == ProviderModelType::ImageGenerator);
    let text_models = models
        .iter()
        .filter(|model| model.model_type == ProviderModelType::TextGenerator);
    let preferred = preferred.filter(|id| text_models.clone().any(|model| model.id == *id));
    let mut seen = HashSet::new();
    let mut selected = preferred
        .into_iter()
        .chain(text_models.map(|model| model.id.as_str()))
        .filter(|id| seen.insert(*id))
        .take(if image.is_some() { 2 } else { 3 })
        .map(str::to_string)
        .collect::<Vec<_>>();
    if let Some(image) = image {
        selected.push(image.id.clone());
    }
    selected
}

pub fn enabled_after_key(previous: bool, first_key: bool, explicit: Option<bool>) -> bool {
    explicit.unwrap_or(previous || first_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog_model(key: &str, model_type: ModelType, marked: bool) -> ModelInfo {
        let kind = match model_type {
            ModelType::TextGenerator => ProviderModelType::TextGenerator,
            ModelType::ImageGenerator => ProviderModelType::ImageGenerator,
            ModelType::TextEmbedder => ProviderModelType::TextEmbedder,
        };
        let mut model = crate::services::provider_models::to_model_info(
            "catalog",
            llm_plugin::ProviderModel {
                id: key.into(),
                name: key.into(),
                model_type: kind,
                capabilities: Default::default(),
                metadata: serde_json::Value::Null,
            },
        );
        model.r#default = marked && model_type == ModelType::TextGenerator;
        model.starter = marked && model_type == ModelType::ImageGenerator;
        model
    }

    fn catalog_provider(key: &str, models: Vec<ModelInfo>) -> ProviderInfo {
        ProviderInfo {
            key: key.into(),
            name: key.into(),
            icon: String::new(),
            icon_dark: String::new(),
            status: "enabled".into(),
            models,
        }
    }

    #[test]
    fn gateway_starts_with_each_offered_providers_default_and_starter_image() {
        let catalog = [
            catalog_provider(
                "openai",
                vec![
                    catalog_model("gpt-flagship", ModelType::TextGenerator, false),
                    catalog_model("gpt-mid", ModelType::TextGenerator, true),
                    catalog_model("gpt-image", ModelType::ImageGenerator, true),
                ],
            ),
            catalog_provider(
                "gemini",
                vec![
                    catalog_model("gemini-mid", ModelType::TextGenerator, true),
                    catalog_model("banana-old", ModelType::ImageGenerator, false),
                    catalog_model("banana", ModelType::ImageGenerator, true),
                ],
            ),
            catalog_provider(
                "anthropic",
                vec![catalog_model("sonnet", ModelType::TextGenerator, true)],
            ),
            catalog_provider(
                "bedrock",
                vec![catalog_model(
                    "routed-elsewhere",
                    ModelType::TextGenerator,
                    true,
                )],
            ),
        ];
        let starter = GatewayStarter::from_catalog(&catalog, |id| !id.starts_with("bedrock/"));
        assert_eq!(
            starter.models,
            [
                "anthropic/sonnet",
                "gemini/gemini-mid",
                "openai/gpt-mid",
                "gemini/banana",
                "openai/gpt-image",
            ]
        );
        assert_eq!(starter.default_model, "anthropic/sonnet");
        assert_eq!(
            starter.default_image_gen_model.as_deref(),
            Some("gemini/banana")
        );

        let text_only = GatewayStarter::from_catalog(&catalog, |id| id == "openai/gpt-mid");
        assert_eq!(text_only.models, ["openai/gpt-mid"]);
        assert_eq!(text_only.default_image_gen_model, None);
        assert_eq!(
            GatewayStarter::from_catalog(&[], |_| true),
            GatewayStarter::default()
        );
    }

    #[test]
    fn defaults_are_bounded_recent_and_exclude_embeddings_and_retired_models() {
        let mut manifest = ProviderManifestV1::from_json(include_bytes!(
            "../../llm-plugin/examples/openai-compatible.provider.json"
        ))
        .unwrap();
        manifest.models = serde_json::from_value(json!([
            {"id":"old","name":"Old","modelType":"text_generator","metadata":{"launchDate":"2024-01-01"}},
            {"id":"image-old","name":"Old image","modelType":"image_generator","metadata":{"launchDate":"2024-01-01"}},
            {"id":"embed","name":"Embedding","modelType":"text_embedder","metadata":{"launchDate":"2026-10-01"}},
            {"id":"new","name":"New","modelType":"text_generator","metadata":{"launchDate":"2026-10-01"}},
            {"id":"retired","name":"Retired","modelType":"text_generator","metadata":{"launchDate":"2026-10-02","deprecated":true}},
            {"id":"second","name":"Second","modelType":"text_generator","metadata":{"launchDate":"2026-09-01"}},
            {"id":"image","name":"Image","modelType":"image_generator","metadata":{"launchDate":"2026-09-01"}}
        ])).unwrap();
        assert_eq!(
            starter_models(&manifest, None),
            vec!["new", "second", "image"]
        );
        assert_eq!(
            starter_models(&manifest, Some("old")),
            vec!["old", "new", "image"]
        );
        assert_eq!(
            starter_models(&manifest, Some("second")),
            vec!["second", "new", "image"]
        );
        for ignored in ["retired", "embed", "image", "missing"] {
            assert_eq!(
                starter_models(&manifest, Some(ignored)),
                vec!["new", "second", "image"]
            );
        }
        manifest
            .models
            .retain(|model| model.model_type == ProviderModelType::TextEmbedder);
        assert!(starter_models(&manifest, Some("embed")).is_empty());
    }

    #[test]
    fn explicit_disabled_state_wins_and_keyless_engines_stay_disabled() {
        assert!(enabled_after_key(false, true, None));
        assert!(!enabled_after_key(false, true, Some(false)));
        assert!(!enabled_after_key(false, false, None));
        assert!(!enabled_after_key(false, false, Some(false)));
        assert!(enabled_after_key(true, false, None));
    }
}
