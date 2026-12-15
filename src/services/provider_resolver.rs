// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::services::grengin_engine::GrenginEngine;
use std::{collections::HashMap, sync::Arc};

use llm_plugin::ProviderPlugin;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use thiserror::Error;

use crate::{
    error::AppError,
    models::ai_engines,
    services::{
        engine_in_use::EngineProvider, grengin_provider::split_model,
        provider_models::find_provider_model, provider_runtime,
    },
    state::SharedState,
};

/// Resolve funding before any prompt or attachment leaves the workspace.
pub async fn model_route(
    state: &SharedState,
    provider: &str,
    model: &str,
) -> Result<(String, String, Option<uuid::Uuid>), AppError> {
    route_model(state, provider, model, false).await
}

pub async fn embedding_model_route(
    state: &SharedState,
    provider: &str,
    model: &str,
) -> Result<(String, String, Option<uuid::Uuid>), AppError> {
    route_model(state, provider, model, true).await
}

async fn route_model(
    state: &SharedState,
    provider: &str,
    model: &str,
    embedding: bool,
) -> Result<(String, String, Option<uuid::Uuid>), AppError> {
    let requested = (provider.to_owned(), model.to_owned(), None);
    if !GrenginEngine::is_key(provider) {
        return Ok(requested);
    }
    let engine = ai_engines::Entity::find()
        .filter(ai_engines::Column::EngineKey.eq(GrenginEngine::KEY))
        .one(&state.database)
        .await
        .map_err(|_| AppError::DbTimeout)?
        .ok_or_else(|| AppError::InvalidLlmProvider {
            provider: provider.into(),
        })?;
    if !engine.is_enabled {
        return Err(AppError::LlmProviderDisabledByAdmin {
            provider: provider.into(),
        });
    }
    if engine.plugin_config.is_some() {
        return Ok(requested); // A pre-existing custom engine owns its own credentials.
    }
    if !embedding && !engine.whitelist_models.iter().any(|id| id == model) {
        return Err(AppError::DepartmentModelNotAllowed {
            provider: provider.into(),
            model: model.into(),
        });
    }
    let (upstream, native) = split_model(model).map_err(|_| AppError::ValidationInvalidField {
        field: "model_name",
    })?;
    let own_key = if embedding {
        direct_engine(state, upstream).await?.is_some()
    } else {
        own_key_covers(state, upstream, native).await?
    };
    if own_key {
        return Ok((upstream.into(), native.into(), Some(engine.id)));
    }
    Ok((GrenginEngine::KEY.into(), model.into(), Some(engine.id)))
}

/// Whether an enabled direct engine with its own key allows `upstream/native`. Such a model is
/// funded by that key, never by the workspace balance; an excluded model falls to Grengin.
pub async fn own_key_covers(
    state: &SharedState,
    upstream: &str,
    native: &str,
) -> Result<bool, AppError> {
    let direct = direct_engine(state, upstream).await?;
    own_key_covers_engine(state, direct.as_ref(), upstream, native).await
}

async fn direct_engine(
    state: &SharedState,
    upstream: &str,
) -> Result<Option<ai_engines::Model>, AppError> {
    ai_engines::Entity::find()
        .filter(ai_engines::Column::EngineKey.eq(upstream))
        .filter(ai_engines::Column::IsEnabled.eq(true))
        .filter(ai_engines::Column::ApiKey.is_not_null())
        .one(&state.database)
        .await
        .map_err(|_| AppError::DbTimeout)
}

pub async fn own_key_covers_engine(
    state: &SharedState,
    direct: Option<&ai_engines::Model>,
    upstream: &str,
    native: &str,
) -> Result<bool, AppError> {
    if let Some(decided) = own_key_decision(direct, native) {
        return Ok(decided);
    }
    let Some(direct) = direct else {
        return Ok(false);
    };
    let allowed = &direct.whitelist_models;
    let unavailable = || AppError::LlmProviderNotConfigured {
        provider: upstream.into(),
    };
    let plugin = resolve_provider(state, upstream)
        .await
        .map_err(|_| unavailable())?;
    let matched = find_provider_model(plugin.as_ref(), upstream, &state.live_models_cache, native)
        .await
        .map_err(|_| unavailable())?;
    Ok(matched.is_some_and(|m| allowed.contains(&m.name)))
}

/// The decision from the direct engine row alone (it is already filtered to enabled engines with
/// a key); `None` means its whitelist may name the model by its catalog display name.
fn own_key_decision(direct: Option<&ai_engines::Model>, native: &str) -> Option<bool> {
    let Some(direct) = direct else {
        return Some(false);
    };
    let allowed = &direct.whitelist_models;
    if allowed.iter().any(|id| id == native) {
        Some(true)
    } else if allowed.is_empty() {
        Some(false)
    } else {
        None
    }
}

#[derive(Debug, Error)]
pub enum ResolveProviderError {
    #[error("provider is not configured")]
    NotConfigured,
    #[error("provider is disabled")]
    Disabled,
    #[error("provider does not exist")]
    Unknown,
}

// Building a provider can take a while. If the engine was edited or its key deleted meanwhile,
// the one just built is thrown away and the engine is read again.
const RESOLVE_ATTEMPTS: usize = 3;

pub async fn resolve_provider(
    state: &SharedState,
    provider_key: &str,
) -> Result<Arc<dyn ProviderPlugin>, ResolveProviderError> {
    for _ in 0..RESOLVE_ATTEMPTS {
        if let Some(provider) = registered_provider(state, provider_key).await? {
            return Ok(provider);
        }
        let engine = enabled_engine(state, provider_key).await?;
        let provider = provider_runtime::build_provider(state, &engine)
            .await
            .map_err(|_| ResolveProviderError::NotConfigured)?;
        if register_if_unchanged(state, &engine, provider.clone()).await {
            return Ok(in_use(state, provider, engine));
        }
    }
    Err(ResolveProviderError::NotConfigured)
}

// An edit saves the engine and replaces its provider under the write lock, so under the read lock
// the two match.
async fn registered_provider(
    state: &SharedState,
    provider_key: &str,
) -> Result<Option<Arc<dyn ProviderPlugin>>, ResolveProviderError> {
    let _no_edit = state.engine_changes.read().await;
    let Some(provider) = state.provider_registry.get_by_str(provider_key).await else {
        return Ok(None);
    };
    let engine = enabled_engine(state, provider_key).await?;
    Ok(Some(in_use(state, provider, engine)))
}

pub async fn registered_providers(
    state: &SharedState,
) -> Result<Vec<Arc<dyn ProviderPlugin>>, sea_orm::DbErr> {
    let _no_edit = state.engine_changes.read().await;
    let mut engines: HashMap<String, ai_engines::Model> = ai_engines::Entity::find()
        .filter(ai_engines::Column::IsEnabled.eq(true))
        .all(&state.database)
        .await?
        .into_iter()
        .map(|engine| (engine.engine_key.clone(), engine))
        .collect();
    let mut providers = Vec::new();
    for descriptor in state.provider_registry.descriptors().await {
        if let Some(engine) = engines.remove(descriptor.id.as_str())
            && let Some(provider) = state.provider_registry.get(&descriptor.id).await
        {
            providers.push(in_use(state, provider, engine));
        }
    }
    Ok(providers)
}

async fn enabled_engine(
    state: &SharedState,
    provider_key: &str,
) -> Result<ai_engines::Model, ResolveProviderError> {
    let engine = ai_engines::Entity::find()
        .filter(ai_engines::Column::EngineKey.eq(provider_key))
        .one(&state.database)
        .await
        .map_err(|_| ResolveProviderError::NotConfigured)?
        .ok_or(ResolveProviderError::Unknown)?;
    if engine.is_enabled {
        Ok(engine)
    } else {
        Err(ResolveProviderError::Disabled)
    }
}

fn in_use(
    state: &SharedState,
    provider: Arc<dyn ProviderPlugin>,
    engine: ai_engines::Model,
) -> Arc<dyn ProviderPlugin> {
    Arc::new(EngineProvider::new(
        state.database.clone(),
        provider,
        engine,
    ))
}

async fn register_if_unchanged(
    state: &SharedState,
    read: &ai_engines::Model,
    provider: Arc<dyn ProviderPlugin>,
) -> bool {
    let _no_edit = state.engine_changes.read().await;
    let current = ai_engines::Entity::find_by_id(read.id)
        .one(&state.database)
        .await;
    let unchanged = current.is_ok_and(|current| current.as_ref() == Some(read));
    if unchanged {
        state.provider_registry.register(provider).await;
    }
    unchanged
}

#[cfg(test)]
mod own_key_tests {
    use super::own_key_decision;
    use crate::models::ai_engines;

    fn direct(whitelist: &[&str]) -> ai_engines::Model {
        serde_json::from_value(serde_json::json!({
            "id": uuid::Uuid::new_v4(), "displayName": "OpenAI", "engineKey": "openai",
            "isEnabled": true, "apiKeyStatus": "valid", "apiKey": "encrypted",
            "apiKeyValidatedAt": null, "pluginConfig": null,
            "whitelistModels": whitelist, "defaultModel": "", "defaultImageGenModel": null,
            "createdAt": chrono::Utc::now(), "updatedAt": chrono::Utc::now()
        }))
        .unwrap()
    }

    #[test]
    fn an_own_key_funds_only_models_its_engine_allows() {
        assert_eq!(own_key_decision(None, "gpt-5"), Some(false));
        assert_eq!(
            own_key_decision(Some(&direct(&["gpt-5"])), "gpt-5"),
            Some(true)
        );
        assert_eq!(own_key_decision(Some(&direct(&[])), "gpt-5"), Some(false));
        // Another entry may be a display name for this model: resolved through the catalog.
        assert_eq!(
            own_key_decision(Some(&direct(&["GPT-5 mini"])), "gpt-5"),
            None
        );
    }
}

#[cfg(test)]
mod registration_tests {
    use super::*;
    use crate::{
        services::{
            department_helpers::tests::security_test_settings, test_database::FreshDatabase,
        },
        state::AppState,
    };
    use chrono::{Duration, Utc};
    use sea_orm::{ActiveModelTrait, Set};

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_provider_built_before_its_key_was_deleted_is_not_kept() {
        let fresh = FreshDatabase::create().await;
        let state = AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        let now = Utc::now();
        ai_engines::Entity::delete_many()
            .filter(ai_engines::Column::EngineKey.eq("openai"))
            .exec(&fresh.db)
            .await
            .expect("no seeded engine");
        let engine = ai_engines::ActiveModel::native("openai".into(), "OpenAI".into(), true, now)
            .insert(&fresh.db)
            .await
            .expect("engine");
        let engine = ai_engines::Entity::find_by_id(engine.id)
            .one(&fresh.db)
            .await
            .expect("engine lookup")
            .expect("engine row");
        let config = provider_runtime::embedded_plugin_config("openai")
            .expect("embedded manifest")
            .expect("engine is embedded");
        let provider =
            provider_runtime::compile_engine(config, "openai", Some("sk-deleted".into()), None)
                .expect("provider");

        let mut deleted: ai_engines::ActiveModel = engine.clone().into();
        deleted.is_enabled = Set(false);
        deleted.updated_at = Set(now + Duration::seconds(1));
        deleted.update(&fresh.db).await.expect("key deleted");
        register_if_unchanged(&state, &engine, provider.clone()).await;
        assert!(state.provider_registry.get_by_str("openai").await.is_none());

        let current = ai_engines::Entity::find_by_id(engine.id)
            .one(&fresh.db)
            .await
            .expect("engine lookup")
            .expect("engine row");
        register_if_unchanged(&state, &current, provider).await;
        assert!(state.provider_registry.get_by_str("openai").await.is_some());
        drop(state);
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_key_deleted_while_its_provider_is_built_is_not_used_even_once() {
        let fresh = FreshDatabase::create().await;
        let state = AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        let now = Utc::now();
        let manifest = provider_runtime::embedded_plugin_config("openai")
            .expect("embedded manifest")
            .expect("engine is embedded");
        ai_engines::Entity::delete_many()
            .filter(ai_engines::Column::EngineKey.eq("openai"))
            .exec(&fresh.db)
            .await
            .expect("no seeded engine");
        let mut engine =
            ai_engines::ActiveModel::native("openai".into(), "OpenAI".into(), true, now);
        engine.api_key = Set(Some(
            crate::auth::encryption::encrypt_key(&state.settings.auth.app_key, b"sk-deleted")
                .expect("encrypted key"),
        ));
        engine.plugin_config = Set(Some(serde_json::to_value(manifest).expect("manifest")));
        let engine = engine.insert(&fresh.db).await.expect("engine");

        // The deletion holds the lock; the request has read the old key and waits to register.
        let deletion = state.engine_changes.write().await;
        let request = tokio::spawn({
            let state = state.clone();
            async move { resolve_provider(&state, "openai").await.map(|_| ()) }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!request.is_finished(), "the provider was built and waits");
        let mut deleted: ai_engines::ActiveModel = engine.into();
        deleted.is_enabled = Set(false);
        deleted.api_key = Set(None);
        deleted.updated_at = Set(now + Duration::seconds(1));
        deleted.update(&fresh.db).await.expect("key deleted");
        drop(deletion);

        let resolved = request.await.expect("request");
        assert!(
            matches!(resolved, Err(ResolveProviderError::Disabled)),
            "{resolved:?}"
        );
        assert!(state.provider_registry.get_by_str("openai").await.is_none());
        drop(state);
        fresh.remove().await;
    }
}
