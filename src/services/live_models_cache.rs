// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use llm_plugin::{ProviderError, ProviderModel, ProviderPlugin};
use tokio::sync::RwLock;

const LIVE_MODELS_TTL: Duration = Duration::from_secs(300);

struct CacheEntry {
    models: Vec<ProviderModel>,
    fetched_at: Instant,
}

#[derive(Default)]
struct CachedModels {
    entries: HashMap<String, CacheEntry>,
    // Counts invalidations. A list fetched before one may come from the engine as it was before
    // the edit, so it is returned to its caller but not kept.
    invalidations: u64,
}

/// Caches live `listModels` results per engine so `GET /models` and per-message
/// pricing lookups don't hit the provider's real endpoint on every request.
/// Entries expire after `LIVE_MODELS_TTL`, and are also invalidated explicitly
/// whenever an engine's plugin_config/api_key changes or the engine is deleted.
#[derive(Default)]
pub struct LiveModelsCache {
    cached: RwLock<CachedModels>,
}

impl LiveModelsCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get_or_fetch(
        &self,
        engine_key: &str,
        provider: &dyn ProviderPlugin,
    ) -> Result<Vec<ProviderModel>, ProviderError> {
        let invalidations = {
            let cached = self.cached.read().await;
            if let Some(entry) = cached.entries.get(engine_key)
                && entry.fetched_at.elapsed() < LIVE_MODELS_TTL
            {
                return Ok(entry.models.clone());
            }
            cached.invalidations
        };
        let models = provider
            .models()
            .ok_or(ProviderError::UnsupportedCapability("models"))?
            .list_models()
            .await?;
        let mut cached = self.cached.write().await;
        if cached.invalidations == invalidations {
            cached.entries.insert(
                engine_key.to_string(),
                CacheEntry {
                    models: models.clone(),
                    fetched_at: Instant::now(),
                },
            );
        }
        Ok(models)
    }

    pub async fn invalidate(&self, engine_key: &str) {
        let mut cached = self.cached.write().await;
        cached.invalidations += 1;
        cached.entries.remove(engine_key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use llm_plugin::{
        ChatProvider, EmbeddingProvider, ImageProvider, ModelId, ModelProvider,
        ProviderCapabilities, ProviderDescriptor, ProviderId, ProviderModelType,
    };
    use tokio::sync::Semaphore;

    struct Engine {
        descriptor: ProviderDescriptor,
        model: &'static str,
        asked: Semaphore,
        answer: Semaphore,
    }

    impl Engine {
        fn new(model: &'static str, answers: usize) -> Self {
            Self {
                descriptor: ProviderDescriptor {
                    id: ProviderId::new("engine"),
                    version: "1".to_string(),
                    name: "Engine".to_string(),
                    capabilities: ProviderCapabilities::default(),
                },
                model,
                asked: Semaphore::new(0),
                answer: Semaphore::new(answers),
            }
        }
    }

    impl ProviderPlugin for Engine {
        fn descriptor(&self) -> &ProviderDescriptor {
            &self.descriptor
        }
        fn chat(&self) -> Option<&dyn ChatProvider> {
            None
        }
        fn embeddings(&self) -> Option<&dyn EmbeddingProvider> {
            None
        }
        fn images(&self) -> Option<&dyn ImageProvider> {
            None
        }
        fn models(&self) -> Option<&dyn ModelProvider> {
            Some(self)
        }
    }

    #[async_trait]
    impl ModelProvider for Engine {
        async fn list_models(&self) -> Result<Vec<ProviderModel>, ProviderError> {
            self.asked.add_permits(1);
            self.answer.acquire().await.unwrap().forget();
            Ok(vec![ProviderModel {
                id: ModelId::new(self.model),
                name: self.model.to_string(),
                model_type: ProviderModelType::TextGenerator,
                capabilities: ProviderCapabilities::default(),
                metadata: serde_json::Value::Null,
            }])
        }
    }

    async fn listed(cache: &LiveModelsCache, engine: &Engine) -> String {
        let models = cache.get_or_fetch("engine", engine).await.unwrap();
        models[0].id.as_str().to_string()
    }

    #[tokio::test]
    async fn a_list_that_arrives_after_an_edit_is_not_kept() {
        for new_list_first in [true, false] {
            let cache = LiveModelsCache::new();
            let (old, new) = (Engine::new("old", 0), Engine::new("new", 2));
            let edit = async {
                old.asked.acquire().await.unwrap().forget();
                cache.invalidate("engine").await;
                if new_list_first {
                    assert_eq!(listed(&cache, &new).await, "new");
                }
                old.answer.add_permits(1);
            };
            let (late, ()) = tokio::join!(listed(&cache, &old), edit);
            assert_eq!(late, "old");
            assert_eq!(listed(&cache, &new).await, "new");
            assert_eq!(listed(&cache, &old).await, "new", "the new list is cached");
            assert_eq!(new.asked.available_permits(), 1);
        }
    }
}
