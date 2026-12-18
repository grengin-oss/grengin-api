// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use async_trait::async_trait;
use llm_plugin::{
    ChatProvider, ChatRequest, ChatSession, EmbeddingProvider, EmbeddingRequest, EmbeddingResult,
    ImageProvider, ImageRequest, ImageResult, ModelProvider, ProviderDescriptor, ProviderError,
    ProviderEventStream, ProviderModel, ProviderPlugin, ToolResult,
};
use sea_orm::{DatabaseConnection, EntityTrait};

use crate::models::ai_engines;

// A provider holds its key in memory, and a chat or a long file keeps its provider for many
// requests. Each request first checks that the engine is still the one the provider was built
// from, so a deleted or replaced key stops being used at the next request.
pub struct EngineProvider {
    provider: Arc<dyn ProviderPlugin>,
    engine: EngineInUse,
}

#[derive(Clone)]
struct EngineInUse {
    database: DatabaseConnection,
    built_from: ai_engines::Model,
}

impl EngineInUse {
    async fn ensure_unchanged(&self) -> Result<(), ProviderError> {
        let current = ai_engines::Entity::find_by_id(self.built_from.id)
            .one(&self.database)
            .await
            .map_err(|error| {
                eprintln!("engine check before a provider request failed: {error}");
                ProviderError::Configuration("the AI engine could not be checked".into())
            })?;
        if current.is_some_and(|current| same_connection(&self.built_from, &current)) {
            Ok(())
        } else {
            Err(ProviderError::Configuration(
                "the AI engine was changed or disabled".into(),
            ))
        }
    }
}

// Other edits, such as the name or the allowed models, don't interrupt running work.
fn same_connection(built_from: &ai_engines::Model, current: &ai_engines::Model) -> bool {
    current.is_enabled
        && current.api_key == built_from.api_key
        && current.plugin_config == built_from.plugin_config
        && current.base_url_override == built_from.base_url_override
}

impl EngineProvider {
    pub fn new(
        database: DatabaseConnection,
        provider: Arc<dyn ProviderPlugin>,
        built_from: ai_engines::Model,
    ) -> Self {
        Self {
            provider,
            engine: EngineInUse {
                database,
                built_from,
            },
        }
    }
}

impl ProviderPlugin for EngineProvider {
    fn descriptor(&self) -> &ProviderDescriptor {
        self.provider.descriptor()
    }

    fn chat(&self) -> Option<&dyn ChatProvider> {
        self.provider.chat().map(|_| self as _)
    }

    fn embeddings(&self) -> Option<&dyn EmbeddingProvider> {
        self.provider.embeddings().map(|_| self as _)
    }

    fn images(&self) -> Option<&dyn ImageProvider> {
        self.provider.images().map(|_| self as _)
    }

    fn models(&self) -> Option<&dyn ModelProvider> {
        self.provider.models().map(|_| self as _)
    }

    fn includes_declared_models(&self) -> bool {
        self.provider.includes_declared_models()
    }
}

#[async_trait]
impl ChatProvider for EngineProvider {
    async fn start(&self, request: ChatRequest) -> Result<Box<dyn ChatSession>, ProviderError> {
        let chat = self
            .provider
            .chat()
            .ok_or(ProviderError::UnsupportedCapability("chat"))?;
        self.engine.ensure_unchanged().await?;
        Ok(Box::new(EngineChatSession {
            session: chat.start(request).await?,
            engine: self.engine.clone(),
        }))
    }
}

struct EngineChatSession {
    session: Box<dyn ChatSession>,
    engine: EngineInUse,
}

#[async_trait]
impl ChatSession for EngineChatSession {
    async fn stream(&mut self) -> Result<ProviderEventStream, ProviderError> {
        self.engine.ensure_unchanged().await?;
        self.session.stream().await
    }

    async fn continue_with_tools(
        &mut self,
        results: Vec<ToolResult>,
    ) -> Result<ProviderEventStream, ProviderError> {
        self.engine.ensure_unchanged().await?;
        self.session.continue_with_tools(results).await
    }
}

#[async_trait]
impl EmbeddingProvider for EngineProvider {
    async fn embed(&self, request: EmbeddingRequest) -> Result<EmbeddingResult, ProviderError> {
        let embeddings = self
            .provider
            .embeddings()
            .ok_or(ProviderError::UnsupportedCapability("embeddings"))?;
        self.engine.ensure_unchanged().await?;
        embeddings.embed(request).await
    }
}

#[async_trait]
impl ImageProvider for EngineProvider {
    async fn generate(&self, request: ImageRequest) -> Result<ImageResult, ProviderError> {
        let images = self
            .provider
            .images()
            .ok_or(ProviderError::UnsupportedCapability("images"))?;
        self.engine.ensure_unchanged().await?;
        images.generate(request).await
    }
}

#[async_trait]
impl ModelProvider for EngineProvider {
    async fn list_models(&self) -> Result<Vec<ProviderModel>, ProviderError> {
        let models = self
            .provider
            .models()
            .ok_or(ProviderError::UnsupportedCapability("models"))?;
        self.engine.ensure_unchanged().await?;
        models.list_models().await
    }

    fn has_live_listing(&self) -> bool {
        self.provider
            .models()
            .is_some_and(|models| models.has_live_listing())
    }

    fn static_models(&self) -> Vec<ProviderModel> {
        self.provider
            .models()
            .map(|models| models.static_models())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn only_connection_changes_stop_running_work() {
        let built_from: ai_engines::Model = serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4(), "displayName": "OpenAI", "engineKey": "openai",
            "isEnabled": true, "apiKeyStatus": "valid", "apiKey": "encrypted",
            "apiKeyValidatedAt": null, "pluginConfig": null,
            "whitelistModels": ["gpt-5"], "defaultModel": "", "defaultImageGenModel": null,
            "createdAt": Utc::now(), "updatedAt": Utc::now()
        }))
        .unwrap();
        let after = |edit: fn(&mut ai_engines::Model)| {
            let mut current = built_from.clone();
            edit(&mut current);
            same_connection(&built_from, &current)
        };
        assert!(after(|engine| {
            engine.display_name = "Our OpenAI".into();
            engine.whitelist_models.push("gpt-5-mini".into());
            engine.updated_at = Utc::now();
        }));
        assert!(!after(|engine| engine.is_enabled = false));
        assert!(!after(|engine| engine.api_key = None));
        assert!(!after(|engine| engine.api_key = Some("rotated".into())));
        assert!(!after(
            |engine| engine.base_url_override = Some("https://other.example".into())
        ));
        assert!(!after(
            |engine| engine.plugin_config = Some(serde_json::json!({}))
        ));
    }
}
