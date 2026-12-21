// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    sync::{RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::{Duration, Instant},
};

use anyhow::{Error, anyhow};
use llm_plugin::{BalanceOperation, ProviderManifestV1};
use serde_json::Value;

use crate::{
    models::ai_engines::PluginConfig,
    services::{
        catalog_download::{MAX_CATALOG_DOCUMENT_BYTES, read_body_capped},
        models_cache::{load_plugin_balance_cached, load_plugin_urls_cached},
    },
};

// std RwLock, not tokio: the read side is called from sync fns such as
// provider_plugin_version that sit inside non-async response mapping.
const MANIFEST_TTL: Duration = Duration::from_secs(300);

#[derive(Clone)]
struct CacheEntry {
    config: PluginConfig,
    fetched_at: Instant,
}

static MANIFEST_CACHE: RwLock<Option<HashMap<String, CacheEntry>>> = RwLock::new(None);

fn read_cache() -> RwLockReadGuard<'static, Option<HashMap<String, CacheEntry>>> {
    MANIFEST_CACHE
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_cache() -> RwLockWriteGuard<'static, Option<HashMap<String, CacheEntry>>> {
    MANIFEST_CACHE
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn cached_plugin_config(engine_key: &str) -> Option<PluginConfig> {
    let cache = read_cache();
    let entry = cache.as_ref()?.get(engine_key)?;
    is_fresh(entry.fetched_at, Instant::now()).then(|| entry.config.clone())
}

fn is_fresh(fetched_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(fetched_at) < MANIFEST_TTL
}

pub fn invalidate(engine_key: &str) {
    if let Some(cache) = write_cache().as_mut() {
        cache.remove(engine_key);
    }
}

pub async fn catalog_plugin_config(
    req_client: &reqwest::Client,
    engine_key: &str,
) -> Result<PluginConfig, Error> {
    if let Some(config) = cached_plugin_config(engine_key) {
        return Ok(config);
    }
    let config = fetch_plugin_config(req_client, engine_key).await?;
    write_cache().get_or_insert_with(HashMap::new).insert(
        engine_key.to_string(),
        CacheEntry {
            config: config.clone(),
            fetched_at: Instant::now(),
        },
    );
    Ok(config)
}

pub async fn prefetch(req_client: &reqwest::Client, engine_keys: &[String]) {
    let pending: Vec<&String> = engine_keys
        .iter()
        .filter(|key| cached_plugin_config(key).is_none())
        .collect();
    if pending.is_empty() {
        return;
    }
    let fetched =
        futures_util::future::join_all(pending.iter().map(|key| async move {
            (key.to_string(), fetch_plugin_config(req_client, key).await)
        }))
        .await;

    let mut guard = write_cache();
    let cache = guard.get_or_insert_with(HashMap::new);
    for (key, result) in fetched {
        match result {
            Ok(config) => {
                cache.insert(
                    key,
                    CacheEntry {
                        config,
                        fetched_at: Instant::now(),
                    },
                );
            }
            Err(error) => eprintln!("catalog manifest for AI engine {key} was not loaded: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{MANIFEST_TTL, is_fresh};

    #[test]
    fn catalog_manifest_cache_expires_at_the_ttl() {
        let fetched_at = Instant::now();
        assert!(is_fresh(
            fetched_at,
            fetched_at + MANIFEST_TTL - Duration::from_millis(1)
        ));
        assert!(!is_fresh(fetched_at, fetched_at + MANIFEST_TTL));
    }
}

async fn fetch_plugin_config(
    req_client: &reqwest::Client,
    engine_key: &str,
) -> Result<PluginConfig, Error> {
    let url = load_plugin_urls_cached(req_client)
        .await?
        .remove(engine_key)
        .ok_or_else(|| anyhow!("provider catalog declares no plugin url for {engine_key}"))?;
    let response = req_client.get(&url).send().await?.error_for_status()?;
    let bytes = read_body_capped(response, MAX_CATALOG_DOCUMENT_BYTES).await?;
    let manifest = ProviderManifestV1::from_json(&bytes)
        .map_err(|error| anyhow!("catalog manifest at {url} is invalid: {error}"))?;
    if manifest.id != engine_key {
        return Err(anyhow!(
            "catalog manifest at {url} declares id {} but is served for {engine_key}",
            manifest.id
        ));
    }
    let manifest = with_catalog_balance(
        manifest,
        load_plugin_balance_cached(req_client, engine_key).await,
    );
    Ok(PluginConfig {
        manifest: serde_json::to_value(&manifest)?,
        configuration: serde_json::json!({}),
        base_url_override: None,
        allow_insecure_http: false,
        allow_private_network: false,
    })
}

// A broken balance spec must never stop the engine itself from loading.
fn with_catalog_balance(
    manifest: ProviderManifestV1,
    balance: Option<Value>,
) -> ProviderManifestV1 {
    let Some(balance) = balance else {
        return manifest;
    };
    if manifest.operations.balance.is_some() {
        return manifest;
    }
    let mut candidate = manifest.clone();
    let outcome = serde_json::from_value::<BalanceOperation>(balance)
        .map_err(|error| error.to_string())
        .and_then(|operation| {
            candidate.operations.balance = Some(operation);
            candidate.validate().map_err(|error| error.to_string())
        });
    match outcome {
        Ok(()) => candidate,
        Err(error) => {
            eprintln!(
                "catalog balance spec for AI engine {} ignored: {error}",
                manifest.id
            );
            manifest
        }
    }
}

#[cfg(test)]
mod balance_tests {
    use serde_json::json;

    use super::*;

    fn manifest() -> ProviderManifestV1 {
        let value = json!({
            "manifestVersion": "1.0",
            "id": "deepseek",
            "version": "1.0",
            "name": "DeepSeek",
            "baseUrl": "https://api.deepseek.com/v1/",
            "credentials": [{"id": "api_key", "type": "secret", "required": true}],
            "capabilities": {},
            "operations": {}
        });
        ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).unwrap()
    }

    fn spec(credential: &str) -> Value {
        json!({
            "method": "GET",
            "bodyEncoding": "none",
            "path": "/user/balance",
            "fromOrigin": true,
            "headers": {"Authorization": {"secret": credential, "prefix": "Bearer "}},
            "response": {"currency": "CNY", "availablePointer": "/total"}
        })
    }

    #[test]
    fn a_valid_catalog_balance_spec_joins_the_manifest() {
        let merged = with_catalog_balance(manifest(), Some(spec("api_key")));
        assert!(merged.operations.balance.is_some_and(|op| op.from_origin));
        assert!(
            with_catalog_balance(manifest(), None)
                .operations
                .balance
                .is_none()
        );
    }

    #[test]
    fn an_invalid_catalog_balance_spec_is_ignored_not_fatal() {
        let unknown_credential = with_catalog_balance(manifest(), Some(spec("other_key")));
        assert!(unknown_credential.operations.balance.is_none());
        let malformed = with_catalog_balance(manifest(), Some(json!({"path": 3})));
        assert!(malformed.operations.balance.is_none());
        assert_eq!(malformed.id, "deepseek");
    }
}
