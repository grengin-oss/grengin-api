// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::{
    auth::encryption::decrypt_key,
    dto::admin_ai::{AIEngineBalance, BalanceStatus, ProviderBalance},
    models::ai_engines,
    services::{
        catalog_download::read_body_capped, grengin_engine::GrenginEngine,
        grengin_grant::GrenginGrant, safe_egress::checked_short_call_builder,
    },
    state::SharedState,
};

const BALANCE_TTL: Duration = Duration::from_secs(30);
const MAX_BALANCE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KimiPlatform {
    International,
    China,
}

impl KimiPlatform {
    fn host(self) -> &'static str {
        match self {
            Self::International => "api.moonshot.ai",
            Self::China => "api.moonshot.cn",
        }
    }

    // Keys from the two platforms are separate accounts billed in different currencies.
    fn currency(self) -> &'static str {
        match self {
            Self::International => "USD",
            Self::China => "CNY",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BalanceSource {
    Grengin,
    DeepSeek,
    Kimi(KimiPlatform),
    OpenRouter,
}

impl BalanceSource {
    // Only the provider's own API host is asked: a proxy or gateway in base_url_override would
    // not serve the account balance, and the key must not be sent anywhere chat would not send it.
    fn for_engine(engine: &ai_engines::Model) -> Option<Self> {
        if GrenginEngine::is_catalog(engine) {
            return Some(Self::Grengin);
        }
        if engine.plugin_config.is_some() {
            return None;
        }
        let host = match engine.base_url_override.as_deref() {
            Some(base_url) => Some(https_host(base_url)?),
            None => None,
        };
        let on = |official: &str| host.as_deref().is_none_or(|host| host == official);
        match engine.engine_key.as_str() {
            "deepseek" if on("api.deepseek.com") => Some(Self::DeepSeek),
            "kimi" => match host.as_deref() {
                None | Some("api.moonshot.ai") => Some(Self::Kimi(KimiPlatform::International)),
                Some("api.moonshot.cn") => Some(Self::Kimi(KimiPlatform::China)),
                Some(_) => None,
            },
            "openrouter" if on("openrouter.ai") => Some(Self::OpenRouter),
            _ => None,
        }
    }

    fn top_up_url(self) -> Option<&'static str> {
        match self {
            Self::DeepSeek => Some("https://platform.deepseek.com/top_up"),
            Self::OpenRouter => Some("https://openrouter.ai/settings/credits"),
            Self::Grengin | Self::Kimi(_) => None,
        }
    }
}

fn https_host(base_url: &str) -> Option<String> {
    let url = Url::parse(base_url).ok()?;
    (url.scheme() == "https" && url.port().is_none())
        .then(|| url.host_str().map(str::to_ascii_lowercase))
        .flatten()
}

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

#[derive(Debug, PartialEq)]
struct Reading {
    balances: Vec<ProviderBalance>,
    can_use: Option<bool>,
    top_up_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchFailure {
    Rejected,
    Transport,
    Response,
}

impl FetchFailure {
    fn class(self) -> &'static str {
        match self {
            Self::Rejected => "rejected",
            Self::Transport => "transport",
            Self::Response => "response",
        }
    }
}

pub async fn engine_balance(state: &SharedState, engine: &ai_engines::Model) -> AIEngineBalance {
    let Some(source) = BalanceSource::for_engine(engine) else {
        return outcome(engine, BalanceStatus::Unsupported, None);
    };
    if let Some(balance) = cached(engine, Instant::now()) {
        return balance;
    }
    let reading = match source {
        BalanceSource::Grengin => grengin_balance().await,
        _ => {
            let Some(api_key) = engine
                .api_key
                .as_ref()
                .and_then(|value| decrypt_key(&state.settings.auth.app_key, value).ok())
                .filter(|key| !key.is_empty())
            else {
                return outcome(engine, BalanceStatus::MissingApiKey, None);
            };
            provider_balance(source, &api_key).await
        }
    };
    let balance = match reading {
        Ok(reading) => outcome(engine, BalanceStatus::Available, Some(reading)),
        Err(failure) => {
            eprintln!(
                "balance for AI engine {} unavailable: {}",
                engine.engine_key,
                failure.class()
            );
            outcome(engine, BalanceStatus::Unavailable, None)
        }
    };
    remember(engine, &balance);
    balance
}

fn outcome(
    engine: &ai_engines::Model,
    status: BalanceStatus,
    reading: Option<Reading>,
) -> AIEngineBalance {
    let reading = reading.unwrap_or(Reading {
        balances: Vec::new(),
        can_use: None,
        top_up_url: None,
    });
    AIEngineBalance {
        engine_key: engine.engine_key.clone(),
        status,
        balances: reading.balances,
        can_use: reading.can_use,
        top_up_url: reading.top_up_url,
        checked_at: Utc::now(),
    }
}

async fn grengin_balance() -> Result<Reading, FetchFailure> {
    let workspace = GrenginGrant::configured()
        .map_err(|_| FetchFailure::Rejected)?
        .workspace()
        .await
        .map_err(|_| FetchFailure::Transport)?;
    let available = workspace
        .available_microdollars
        .or(workspace.balance_microdollars)
        .ok_or(FetchFailure::Response)?;
    Ok(Reading {
        balances: vec![ProviderBalance {
            currency: "USD".to_string(),
            available_micros: available,
            granted_micros: None,
        }],
        can_use: Some(matches!(workspace.engine_state, "on" | "low")),
        top_up_url: workspace.top_up_url,
    })
}

async fn provider_balance(source: BalanceSource, api_key: &str) -> Result<Reading, FetchFailure> {
    let client = checked_short_call_builder()
        .build()
        .map_err(|_| FetchFailure::Transport)?;
    let reading = match source {
        BalanceSource::DeepSeek => {
            deepseek_reading(&get(&client, "https://api.deepseek.com/user/balance", api_key).await?)
        }
        BalanceSource::Kimi(platform) => {
            let url = format!("https://{}/v1/users/me/balance", platform.host());
            kimi_reading(&get(&client, &url, api_key).await?, platform)
        }
        BalanceSource::OpenRouter => {
            match get(&client, "https://openrouter.ai/api/v1/credits", api_key).await {
                Ok(body) => openrouter_credits_reading(&body),
                // Organization accounts answer /credits only to management keys; the key's own
                // remaining limit is the next best answer.
                Err(FetchFailure::Rejected) => openrouter_key_reading(
                    &get(&client, "https://openrouter.ai/api/v1/key", api_key).await?,
                ),
                Err(failure) => return Err(failure),
            }
        }
        BalanceSource::Grengin => return Err(FetchFailure::Response),
    }
    .ok_or(FetchFailure::Response)?;
    Ok(Reading {
        top_up_url: source.top_up_url().map(str::to_string),
        ..reading
    })
}

async fn get(client: &reqwest::Client, url: &str, api_key: &str) -> Result<Value, FetchFailure> {
    let response = client
        .get(url)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|_| FetchFailure::Transport)?;
    match response.status() {
        status if status.is_success() => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(FetchFailure::Rejected),
        _ => return Err(FetchFailure::Transport),
    }
    let bytes = read_body_capped(response, MAX_BALANCE_BYTES)
        .await
        .map_err(|_| FetchFailure::Transport)?;
    serde_json::from_slice(&bytes).map_err(|_| FetchFailure::Response)
}

// Providers send amounts as JSON numbers or decimal strings.
fn micros(value: &Value) -> Option<i64> {
    let amount = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    let scaled = (amount * 1_000_000.0).round();
    (scaled.is_finite() && scaled.abs() < i64::MAX as f64).then_some(scaled as i64)
}

fn currency(value: &Value) -> Option<String> {
    let code = value.as_str()?.trim();
    (code.len() == 3 && code.bytes().all(|byte| byte.is_ascii_alphabetic()))
        .then(|| code.to_ascii_uppercase())
}

fn deepseek_reading(body: &Value) -> Option<Reading> {
    #[derive(Deserialize)]
    struct Document {
        is_available: Option<bool>,
        balance_infos: Vec<Value>,
    }
    let document = Document::deserialize(body).ok()?;
    let balances = document
        .balance_infos
        .iter()
        .map(|info| {
            Some(ProviderBalance {
                currency: currency(info.get("currency")?)?,
                available_micros: micros(info.get("total_balance")?)?,
                granted_micros: info.get("granted_balance").and_then(micros),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Reading {
        balances,
        can_use: document.is_available,
        top_up_url: None,
    })
}

fn kimi_reading(body: &Value, platform: KimiPlatform) -> Option<Reading> {
    if body
        .get("code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
    {
        return None;
    }
    let data = body.get("data")?;
    let available = micros(data.get("available_balance")?)?;
    Some(Reading {
        balances: vec![ProviderBalance {
            currency: platform.currency().to_string(),
            available_micros: available,
            granted_micros: data.get("voucher_balance").and_then(micros),
        }],
        can_use: Some(available > 0),
        top_up_url: None,
    })
}

fn openrouter_credits_reading(body: &Value) -> Option<Reading> {
    let data = body.get("data")?;
    let available =
        micros(data.get("total_credits")?)?.checked_sub(micros(data.get("total_usage")?)?)?;
    let granted = match (data.get("grant_credits"), data.get("grant_usage")) {
        (Some(credits), Some(usage)) => micros(credits)?.checked_sub(micros(usage)?),
        _ => None,
    };
    Some(usd_reading(available, granted))
}

// A null limit_remaining means the key has no limit of its own, which says nothing about
// the account's credits.
fn openrouter_key_reading(body: &Value) -> Option<Reading> {
    let remaining = micros(body.get("data")?.get("limit_remaining")?)?;
    Some(usd_reading(remaining, None))
}

fn usd_reading(available: i64, granted: Option<i64>) -> Reading {
    Reading {
        balances: vec![ProviderBalance {
            currency: "USD".to_string(),
            available_micros: available,
            granted_micros: granted,
        }],
        can_use: Some(available > 0),
        top_up_url: None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn engine(key: &str, base_url_override: Option<&str>) -> ai_engines::Model {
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
            base_url_override: base_url_override.map(str::to_string),
            api_key_validated_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn only_official_hosts_of_supported_catalog_engines_are_asked() {
        let source = |key, url| BalanceSource::for_engine(&engine(key, url));
        assert_eq!(source("deepseek", None), Some(BalanceSource::DeepSeek));
        assert_eq!(
            source("deepseek", Some("https://api.deepseek.com/v1/")),
            Some(BalanceSource::DeepSeek)
        );
        assert_eq!(
            source("deepseek", Some("https://proxy.example.com/v1/")),
            None
        );
        assert_eq!(
            source("deepseek", Some("http://api.deepseek.com/v1/")),
            None
        );
        assert_eq!(
            source("deepseek", Some("https://api.deepseek.com:8443/")),
            None
        );
        assert_eq!(
            source("kimi", None),
            Some(BalanceSource::Kimi(KimiPlatform::International))
        );
        assert_eq!(
            source("kimi", Some("https://api.moonshot.cn/v1/")),
            Some(BalanceSource::Kimi(KimiPlatform::China))
        );
        assert_eq!(source("openrouter", None), Some(BalanceSource::OpenRouter));
        assert_eq!(source("openai", None), None);
        assert_eq!(source("glm", None), None);
        assert_eq!(source("grengin", None), Some(BalanceSource::Grengin));

        let mut custom = engine("deepseek", None);
        custom.plugin_config = Some(json!({}));
        assert_eq!(BalanceSource::for_engine(&custom), None);
        let mut keyed_grengin = engine("grengin", None);
        keyed_grengin.api_key = Some("encrypted".to_string());
        assert_eq!(BalanceSource::for_engine(&keyed_grengin), None);
    }

    #[test]
    fn amounts_become_micros_from_numbers_and_strings() {
        assert_eq!(micros(&json!("110.00")), Some(110_000_000));
        assert_eq!(micros(&json!(74.5)), Some(74_500_000));
        assert_eq!(micros(&json!(" 0.000001 ")), Some(1));
        assert_eq!(micros(&json!(-1.25)), Some(-1_250_000));
        assert_eq!(micros(&json!("ten")), None);
        assert_eq!(micros(&json!(null)), None);
        assert_eq!(micros(&json!(1e300)), None);
    }

    #[test]
    fn deepseek_reports_every_currency() {
        let reading = deepseek_reading(&json!({
            "is_available": true,
            "balance_infos": [
                {"currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00", "topped_up_balance": "100.00"},
                {"currency": "USD", "total_balance": 3.5, "granted_balance": "0.00", "topped_up_balance": "3.50"}
            ]
        }))
        .unwrap();
        assert_eq!(reading.can_use, Some(true));
        assert_eq!(
            reading.balances,
            vec![
                ProviderBalance {
                    currency: "CNY".into(),
                    available_micros: 110_000_000,
                    granted_micros: Some(10_000_000)
                },
                ProviderBalance {
                    currency: "USD".into(),
                    available_micros: 3_500_000,
                    granted_micros: Some(0)
                },
            ]
        );
        assert!(deepseek_reading(&json!({"balance_infos": [{"currency": "CNY"}]})).is_none());
    }

    #[test]
    fn kimi_currency_follows_the_platform() {
        let body = json!({"code": 0, "data": {"available_balance": 49.58, "voucher_balance": 46.58, "cash_balance": 3.0}, "status": true});
        let reading = kimi_reading(&body, KimiPlatform::China).unwrap();
        assert_eq!(reading.balances[0].currency, "CNY");
        assert_eq!(reading.balances[0].available_micros, 49_580_000);
        assert_eq!(reading.balances[0].granted_micros, Some(46_580_000));
        assert_eq!(reading.can_use, Some(true));
        let international = kimi_reading(&body, KimiPlatform::International).unwrap();
        assert_eq!(international.balances[0].currency, "USD");
        assert!(
            kimi_reading(
                &json!({"code": 5, "data": {"available_balance": 1}}),
                KimiPlatform::China
            )
            .is_none()
        );
        let empty = json!({"code": 0, "data": {"available_balance": 0}});
        assert_eq!(
            kimi_reading(&empty, KimiPlatform::China).unwrap().can_use,
            Some(false)
        );
    }

    #[test]
    fn openrouter_balance_is_credits_minus_usage() {
        let reading = openrouter_credits_reading(
            &json!({"data": {"total_credits": 100.5, "total_usage": 25.75}}),
        )
        .unwrap();
        assert_eq!(reading.balances[0].available_micros, 74_750_000);
        assert_eq!(reading.balances[0].granted_micros, None);
        let granted = openrouter_credits_reading(&json!({"data": {"total_credits": 10, "total_usage": 2, "grant_credits": 5, "grant_usage": 1.5}})).unwrap();
        assert_eq!(granted.balances[0].granted_micros, Some(3_500_000));
        let key = openrouter_key_reading(
            &json!({"data": {"limit": 100, "limit_remaining": 74.5, "usage": 25.5}}),
        )
        .unwrap();
        assert_eq!(key.balances[0].available_micros, 74_500_000);
        assert!(
            openrouter_key_reading(&json!({"data": {"limit": null, "limit_remaining": null}}))
                .is_none()
        );
    }

    #[test]
    fn a_changed_engine_misses_the_cache() {
        let mut row = engine("deepseek", None);
        let balance = outcome(&row, BalanceStatus::Unavailable, None);
        remember(&row, &balance);
        assert!(cached(&row, Instant::now()).is_some());
        assert!(cached(&row, Instant::now() + BALANCE_TTL).is_none());
        row.updated_at += chrono::Duration::seconds(1);
        assert!(cached(&row, Instant::now()).is_none());
    }
}
