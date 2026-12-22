// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use llm_plugin::{BalanceReport, ProviderError, ProviderManifestV1};
use uuid::Uuid;

use crate::{
    dto::admin_ai::{AIEngineBalance, BalanceStatus, ProviderBalance},
    models::ai_engines,
    services::{
        grengin_engine::GrenginEngine,
        grengin_grant::GrenginGrant,
        provider_runtime::{build_provider, parse_manifest, plugin_config_for},
    },
    state::SharedState,
};

const BALANCE_TTL: Duration = Duration::from_secs(30);
const LIST_BALANCE_WAIT: Duration = Duration::from_secs(5);

struct CachedBalance {
    engine_updated_at: DateTime<Utc>,
    fetched_at: Instant,
    balance: AIEngineBalance,
}

static BALANCE_CACHE: Mutex<Option<HashMap<Uuid, CachedBalance>>> = Mutex::new(None);

fn cached(engine: &ai_engines::Model, now: Instant) -> Option<AIEngineBalance> {
    let guard = BALANCE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = guard.as_ref()?.get(&engine.id)?;
    (entry.engine_updated_at == engine.updated_at
        && now.saturating_duration_since(entry.fetched_at) < BALANCE_TTL)
        .then(|| entry.balance.clone())
}

fn remember(engine: &ai_engines::Model, balance: &AIEngineBalance) {
    let mut guard = BALANCE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let cache = guard.get_or_insert_with(HashMap::new);
    cache.retain(|_, entry| entry.fetched_at.elapsed() < BALANCE_TTL);
    cache.insert(
        engine.id,
        CachedBalance {
            engine_updated_at: engine.updated_at,
            fetched_at: Instant::now(),
            balance: balance.clone(),
        },
    );
}

pub async fn engine_balance(state: &SharedState, engine: &ai_engines::Model) -> AIEngineBalance {
    if !GrenginEngine::is_catalog(engine) {
        let manifest = match plugin_config_for(&state.req_client, engine).await {
            Ok(config) => parse_manifest(&config).ok(),
            Err(_) => return outcome(engine, BalanceStatus::Unavailable, None),
        };
        if let Some(status) = precheck(manifest.as_ref(), engine) {
            return outcome(engine, status, None);
        }
    }
    if let Some(balance) = cached(engine, Instant::now()) {
        return balance;
    }
    let report = if GrenginEngine::is_catalog(engine) {
        grengin_balance().await
    } else {
        plugin_balance(state, engine).await
    };
    let balance = match report {
        Ok(report) => outcome(engine, BalanceStatus::Available, Some(report)),
        Err(error) => {
            eprintln!(
                "balance for AI engine {} unavailable: {}",
                engine.engine_key,
                failure_class(&error)
            );
            outcome(engine, BalanceStatus::Unavailable, None)
        }
    };
    remember(engine, &balance);
    balance
}

// For the engine list: every engine is asked at once, and one that hasn't answered in time reads
// as unavailable instead of holding the list up.
pub async fn engine_balances(
    state: &SharedState,
    engines: &[ai_engines::Model],
) -> HashMap<Uuid, AIEngineBalance> {
    futures_util::future::join_all(engines.iter().map(|engine| async move {
        let balance = tokio::time::timeout(LIST_BALANCE_WAIT, engine_balance(state, engine))
            .await
            .unwrap_or_else(|_| outcome(engine, BalanceStatus::Unavailable, None));
        (engine.id, balance)
    }))
    .await
    .into_iter()
    .collect()
}

// Decides without any outbound call whether the engine's plugin can be asked at all.
fn precheck(
    manifest: Option<&ProviderManifestV1>,
    engine: &ai_engines::Model,
) -> Option<BalanceStatus> {
    let Some(manifest) = manifest.filter(|manifest| manifest.operations.balance.is_some()) else {
        return Some(BalanceStatus::Unsupported);
    };
    let needs_key = manifest
        .credentials
        .iter()
        .any(|credential| credential.required);
    (needs_key && engine.api_key.is_none()).then_some(BalanceStatus::MissingApiKey)
}

async fn plugin_balance(
    state: &SharedState,
    engine: &ai_engines::Model,
) -> Result<BalanceReport, ProviderError> {
    let provider = build_provider(state, engine)
        .await
        .map_err(|_| ProviderError::Configuration("provider could not be loaded".into()))?;
    let balance = provider
        .balance()
        .ok_or(ProviderError::UnsupportedCapability("balance"))?;
    balance.balance().await
}

async fn grengin_balance() -> Result<BalanceReport, ProviderError> {
    let workspace = GrenginGrant::configured()?.workspace().await?;
    let available = workspace
        .available_microdollars
        .or(workspace.balance_microdollars)
        .ok_or_else(|| ProviderError::ResponseMapping("Grengin reported no balance".into()))?;
    Ok(BalanceReport {
        balances: vec![llm_plugin::AccountBalance {
            currency: "USD".to_string(),
            available_micros: available,
            granted_micros: None,
        }],
        can_use: Some(matches!(workspace.engine_state, "on" | "low")),
        top_up_url: workspace.top_up_url,
    })
}

fn failure_class(error: &ProviderError) -> &'static str {
    match error.underlying() {
        ProviderError::HttpStatus {
            status: 401 | 403, ..
        } => "rejected",
        ProviderError::HttpStatus { .. }
        | ProviderError::Transport(_)
        | ProviderError::QuotaExhausted
        | ProviderError::PaymentRequired => "transport",
        ProviderError::ResponseMapping(_)
        | ProviderError::ResponseTooLarge
        | ProviderError::PayloadMapping(_) => "response",
        _ => "configuration",
    }
}

fn outcome(
    engine: &ai_engines::Model,
    status: BalanceStatus,
    report: Option<BalanceReport>,
) -> AIEngineBalance {
    let report = report.unwrap_or(BalanceReport {
        balances: Vec::new(),
        can_use: None,
        top_up_url: None,
    });
    AIEngineBalance {
        engine_key: engine.engine_key.clone(),
        status,
        balances: report
            .balances
            .into_iter()
            .map(|balance| ProviderBalance {
                currency: balance.currency,
                available_micros: balance.available_micros,
                granted_micros: balance.granted_micros,
            })
            .collect(),
        can_use: report.can_use,
        top_up_url: report.top_up_url,
        checked_at: Utc::now(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn engine(key: &str) -> ai_engines::Model {
        let now = Utc::now();
        ai_engines::Model {
            id: Uuid::new_v4(),
            display_name: key.to_string(),
            is_enabled: true,
            engine_key: key.to_string(),
            api_key_status: ai_engines::ApiKeyStatus::NotValidated,
            api_key: None,
            whitelist_models: Vec::new(),
            default_model: String::new(),
            default_image_gen_model: None,
            plugin_config: None,
            base_url_override: None,
            api_key_validated_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn manifest(balance: Option<serde_json::Value>) -> ProviderManifestV1 {
        let mut operations = json!({});
        if let Some(balance) = balance {
            operations["balance"] = balance;
        }
        let value = json!({
            "manifestVersion": "1.0",
            "id": "deepseek",
            "version": "1.0",
            "name": "DeepSeek",
            "baseUrl": "https://api.deepseek.com/v1/",
            "credentials": [{"id": "api_key", "type": "secret", "required": true}],
            "capabilities": {},
            "operations": operations
        });
        ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).unwrap()
    }

    #[test]
    fn only_plugins_that_declare_balance_are_asked() {
        let mut row = engine("deepseek");
        assert_eq!(
            precheck(Some(&manifest(None)), &row),
            Some(BalanceStatus::Unsupported)
        );
        assert_eq!(precheck(None, &row), Some(BalanceStatus::Unsupported));
        let declared = manifest(Some(json!({
            "method": "GET",
            "bodyEncoding": "none",
            "path": "/user/balance",
            "fromOrigin": true,
            "headers": {"Authorization": {"secret": "api_key", "prefix": "Bearer "}},
            "response": {"currency": "CNY", "availablePointer": "/total"}
        })));
        assert_eq!(
            precheck(Some(&declared), &row),
            Some(BalanceStatus::MissingApiKey)
        );
        row.api_key = Some("encrypted".to_string());
        assert_eq!(precheck(Some(&declared), &row), None);
    }

    #[test]
    fn a_changed_engine_misses_the_cache() {
        let mut row = engine("deepseek");
        let balance = outcome(&row, BalanceStatus::Unavailable, None);
        remember(&row, &balance);
        assert!(cached(&row, Instant::now()).is_some());
        assert!(cached(&row, Instant::now() + BALANCE_TTL).is_none());
        row.updated_at += chrono::Duration::seconds(1);
        assert!(cached(&row, Instant::now()).is_none());
    }
}
