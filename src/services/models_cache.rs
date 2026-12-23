// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Error, anyhow};
use futures_util::{
    FutureExt,
    future::{BoxFuture, Shared},
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OnceCell, RwLock};

use crate::{
    dto::{
        discovery::DiscoveryListResponse,
        models::{ModelInfo, ModelType, ProviderInfo},
    },
    services::{
        catalog_download::{MAX_CATALOG_DOCUMENT_BYTES, read_body_capped},
        model_picker::{
            PRICE_TIERS_URL, PickerMetadata, SPECIALTIES_URL, catalog_recommended,
            catalog_specialty, catalog_summary,
        },
    },
};

const PROVIDERS_URLS: [&str; 2] = [
    "https://meta.grengin.com/ai-providers.json",
    "https://meta.grengin.com/providers.json",
];
const TITLE_GENERATORS_URL: &str = "https://meta.grengin.com/common/title_generators.json";
// Catalog edits (prices, tiers, specialties) reach running servers without a release.
const REFRESH_AFTER: Duration = Duration::from_secs(60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);
static LAST_REFRESH_ATTEMPT: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));
// A download older than this may have been frozen with its Lambda environment between
// invocations; its connections are likely dead, so later callers start their own.
const JOIN_WINDOW: Duration = Duration::from_secs(20);
static INITIAL_LOAD: LazyLock<SingleFlight<ProvidersCache>> =
    LazyLock::new(|| SingleFlight::new(JOIN_WINDOW));

#[derive(Clone)]
pub struct ProvidersCache {
    pub providers: Vec<ProviderInfo>,
    pub models_by_key: HashMap<String, ModelInfo>,
    pub title_model_by_engine: HashMap<String, String>,
    pub plugin_url_by_key: HashMap<String, String>,
    // Kept beside plugin.json because runtimes older than the balance operation reject manifests
    // that contain it, while every runtime reads this index leniently.
    pub plugin_balance_by_key: HashMap<String, Value>,
    pub picker: PickerMetadata,
    fetched_at: Instant,
}

static PROVIDERS_CACHE: OnceCell<RwLock<Option<ProvidersCache>>> = OnceCell::const_new();

async fn providers_cache() -> &'static RwLock<Option<ProvidersCache>> {
    PROVIDERS_CACHE
        .get_or_init(|| async { RwLock::new(None) })
        .await
}

pub async fn load_models_cache(req_client: &reqwest::Client) -> Result<ProvidersCache, Error> {
    if let Some(cached) = providers_cache().await.read().await.as_ref() {
        if cached.fetched_at.elapsed() >= REFRESH_AFTER && claim_refresh() {
            let client = req_client.clone();
            tokio::spawn(async move {
                if let Err(error) = refresh_models_cache(&client).await {
                    eprintln!("models catalog refresh failed; serving the previous copy: {error}");
                }
            });
        }
        return Ok(cached.clone());
    }

    let (load, joined) = INITIAL_LOAD.join_or_start(|| initial_download(req_client.clone()));
    match load.await {
        Ok(cache) => Ok(cache),
        // Joining saves a download, never an attempt: a caller whose joined load failed gets one
        // of its own, shared with the other callers that joined the failed one.
        Err(_) if joined => INITIAL_LOAD
            .join_or_start(|| initial_download(req_client.clone()))
            .0
            .await
            .map_err(|error| anyhow!("{error:#}")),
        Err(error) => Err(anyhow!("{error:#}")),
    }
}

// The first request after a cold start would otherwise wait for the whole catalog download.
pub fn spawn_models_cache_prefetch(req_client: reqwest::Client) {
    tokio::spawn(async move {
        if let Err(error) = load_models_cache(&req_client).await {
            eprintln!("models catalog prefetch failed; the first request will retry: {error}");
        }
    });
}

type SharedLoad<T> = Shared<BoxFuture<'static, Result<T, Arc<Error>>>>;

struct SingleFlight<T: Clone> {
    join_window: Duration,
    current: Mutex<Option<(Instant, SharedLoad<T>)>>,
}

impl<T: Clone + Send + Sync + 'static> SingleFlight<T> {
    fn new(join_window: Duration) -> Self {
        Self {
            join_window,
            current: Mutex::new(None),
        }
    }

    fn join_or_start(
        &self,
        start: impl FnOnce() -> BoxFuture<'static, Result<T, Arc<Error>>>,
    ) -> (SharedLoad<T>, bool) {
        let mut current = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((started, load)) = current.as_ref()
            && started.elapsed() < self.join_window
            && !matches!(load.peek(), Some(Err(_)))
        {
            return (load.clone(), true);
        }
        let load = start().shared();
        *current = Some((Instant::now(), load.clone()));
        (load, false)
    }
}

fn initial_download(
    req_client: reqwest::Client,
) -> BoxFuture<'static, Result<ProvidersCache, Arc<Error>>> {
    async move {
        let cache = build_providers_cache(fetch_all(&req_client, None).await.map_err(Arc::new)?);
        let mut write_guard = providers_cache().await.write().await;
        if let Some(cached) = write_guard.as_ref() {
            return Ok(cached.clone());
        }
        *write_guard = Some(cache.clone());
        Ok(cache)
    }
    .boxed()
}

// One background refresh at a time, and a failing catalog is retried every few minutes,
// not on every request.
impl ProvidersCache {
    // Chat and image models per provider key (lower-cased); embedders are not offered in chat.
    fn selectable_model_counts(&self) -> HashMap<String, usize> {
        self.providers
            .iter()
            .map(|provider| {
                let count = provider
                    .models
                    .iter()
                    .filter(|model| model.model_type != ModelType::TextEmbedder)
                    .count();
                (provider.key.to_ascii_lowercase(), count)
            })
            .collect()
    }
}

// The browse view lists every catalog provider, installed or not, so its model counts come from
// the shared model catalog rather than from the installed engines in GET /models.
pub async fn with_catalog_model_counts(
    req_client: &reqwest::Client,
    mut list: DiscoveryListResponse,
) -> DiscoveryListResponse {
    let Ok(cache) = load_models_cache(req_client).await else {
        return list;
    };
    let counts = cache.selectable_model_counts();
    for provider in &mut list.providers {
        provider.model_count = counts.get(&provider.id.to_ascii_lowercase()).copied();
    }
    list
}

fn claim_refresh() -> bool {
    let mut last = LAST_REFRESH_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if last.is_some_and(|attempt| attempt.elapsed() < RETRY_AFTER) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

pub async fn refresh_models_cache(req_client: &reqwest::Client) -> Result<ProvidersCache, Error> {
    let previous = providers_cache().await.read().await.clone();
    let refreshed = build_providers_cache(fetch_all(req_client, previous.as_ref()).await?);
    let mut write_guard = providers_cache().await.write().await;
    *write_guard = Some(refreshed.clone());
    Ok(refreshed)
}

pub async fn load_providers_cached(
    req_client: &reqwest::Client,
) -> Result<Vec<ProviderInfo>, Error> {
    Ok(load_models_cache(req_client).await?.providers)
}

pub async fn load_plugin_balance_cached(
    req_client: &reqwest::Client,
    engine_key: &str,
) -> Option<Value> {
    load_models_cache(req_client)
        .await
        .ok()?
        .plugin_balance_by_key
        .get(engine_key)
        .cloned()
}

pub async fn load_plugin_urls_cached(
    req_client: &reqwest::Client,
) -> Result<HashMap<String, String>, Error> {
    Ok(load_models_cache(req_client).await?.plugin_url_by_key)
}

pub async fn get_model_info_cached(
    req_client: &reqwest::Client,
    provider_key: &str,
    model_key: &str,
) -> Result<Option<ModelInfo>, Error> {
    let cache = load_models_cache(req_client).await?;
    Ok(find_provider_model(&cache.providers, provider_key, model_key).cloned())
}

pub async fn catalog_default_model(
    req_client: &reqwest::Client,
    provider_key: &str,
) -> Option<String> {
    let cache = load_models_cache(req_client).await.ok()?;
    cache
        .providers
        .iter()
        .find(|provider| provider.key.eq_ignore_ascii_case(provider_key))?
        .models
        .iter()
        .find(|model| model.r#default && model.model_type == ModelType::TextGenerator)
        .map(|model| model.key.clone())
}

// Engines that come from a provider plugin rather than the catalog lists (the Grengin gateway)
// still have a catalog entry with their icons; /models uses it instead of sending none.
pub fn provider_icons(providers: &[ProviderInfo]) -> HashMap<String, (String, String)> {
    providers
        .iter()
        .map(|provider| {
            (
                provider.key.to_ascii_lowercase(),
                (provider.icon.clone(), provider.icon_dark.clone()),
            )
        })
        .collect()
}

fn find_provider_model<'a>(
    providers: &'a [ProviderInfo],
    provider_key: &str,
    model_key: &str,
) -> Option<&'a ModelInfo> {
    providers
        .iter()
        .find(|provider| provider.key.eq_ignore_ascii_case(provider_key))?
        .models
        .iter()
        .find(|model| model.key == model_key || model.name == model_key)
}

struct FetchedData {
    providers: Vec<ProviderInfo>,
    title_model_by_engine: HashMap<String, String>,
    plugin_url_by_key: HashMap<String, String>,
    plugin_balance_by_key: HashMap<String, Value>,
    picker: PickerMetadata,
    complete: bool,
}

fn build_providers_cache(mut data: FetchedData) -> ProvidersCache {
    for model in data
        .providers
        .iter_mut()
        .flat_map(|provider| provider.models.iter_mut())
    {
        data.picker.annotate(model);
    }
    let mut models_by_key = HashMap::new();
    for provider in &data.providers {
        for model in &provider.models {
            models_by_key
                .entry(model.key.clone())
                .or_insert_with(|| model.clone());
            if model.key != model.name {
                models_by_key
                    .entry(model.name.clone())
                    .or_insert_with(|| model.clone());
            }
        }
    }
    ProvidersCache {
        providers: data.providers,
        models_by_key,
        title_model_by_engine: data.title_model_by_engine,
        plugin_url_by_key: data.plugin_url_by_key,
        plugin_balance_by_key: data.plugin_balance_by_key,
        picker: data.picker,
        // A copy that kept older data for a failed document is refreshed again soon.
        fetched_at: if data.complete {
            Instant::now()
        } else {
            Instant::now()
                .checked_sub(REFRESH_AFTER - RETRY_AFTER)
                .unwrap_or_else(Instant::now)
        },
    }
}

async fn fetch_all(
    req_client: &reqwest::Client,
    previous: Option<&ProvidersCache>,
) -> Result<FetchedData, Error> {
    let (providers, title_model_by_engine, specialties, price_tiers) = tokio::join!(
        fetch_providers(req_client),
        fetch_title_models(req_client),
        fetch_json(req_client, SPECIALTIES_URL),
        fetch_json(req_client, PRICE_TIERS_URL),
    );
    let (providers, plugin_url_by_key, plugin_balance_by_key) = providers?;
    let complete = title_model_by_engine.is_ok() && specialties.is_ok() && price_tiers.is_ok();
    let picker = previous
        .map(|cache| cache.picker.clone())
        .unwrap_or_else(PickerMetadata::built_in)
        .with_catalog(specialties.ok(), price_tiers.ok());
    let title_model_by_engine = title_model_by_engine.unwrap_or_else(|error| {
        eprintln!("title generators fetch failed; keeping the previous list: {error}");
        previous
            .map(|cache| cache.title_model_by_engine.clone())
            .unwrap_or_default()
    });
    Ok(FetchedData {
        providers,
        title_model_by_engine,
        plugin_url_by_key,
        plugin_balance_by_key,
        picker,
        complete,
    })
}

async fn fetch_providers(
    req_client: &reqwest::Client,
) -> Result<
    (
        Vec<ProviderInfo>,
        HashMap<String, String>,
        HashMap<String, Value>,
    ),
    Error,
> {
    let providers_value = fetch_json_candidates(req_client, &PROVIDERS_URLS).await?;
    let providers_array = providers_value
        .as_array()
        .ok_or_else(|| anyhow!("providers.json root is not an array"))?;

    let mut stubs = Vec::with_capacity(providers_array.len());
    let mut plugin_url_by_key = HashMap::new();
    let mut plugin_balance_by_key = HashMap::new();
    for provider_value in providers_array {
        let stub = parse_provider_stub(provider_value)?;
        if let Some(plugin_url) = stub.plugin_url.clone() {
            plugin_url_by_key.insert(stub.provider.key.clone(), plugin_url);
        }
        if let Some(balance) = provider_value
            .pointer("/plugin/balance")
            .filter(|balance| !balance.is_null())
        {
            plugin_balance_by_key.insert(stub.provider.key.clone(), balance.clone());
        }
        stubs.push(stub);
    }

    // The catalog is now ~15 providers x up to 3 model lists; fetching those
    // serially made every cold /models call wait on ~45 round trips.
    let providers = futures_util::future::try_join_all(stubs.into_iter().map(|stub| async move {
        let ProviderStub {
            mut provider,
            text_url,
            image_url,
            embed_url,
            plugin_url: _,
        } = stub;
        let key = provider.key.clone();
        let (text, image, embed) = tokio::join!(
            async {
                match text_url {
                    Some(url) => fetch_text_models(req_client, &url).await,
                    None => Ok(Vec::new()),
                }
            },
            async {
                match image_url {
                    Some(url) => fetch_image_models(req_client, &url).await,
                    None => Ok(Vec::new()),
                }
            },
            async {
                match embed_url {
                    Some(url) => fetch_embed_models(req_client, &url, &key).await,
                    None => Ok(Vec::new()),
                }
            },
        );
        provider.models = [text?, image?, embed?].concat();
        Ok::<ProviderInfo, Error>(provider)
    }))
    .await?;

    Ok((providers, plugin_url_by_key, plugin_balance_by_key))
}

async fn fetch_title_models(
    req_client: &reqwest::Client,
) -> Result<HashMap<String, String>, Error> {
    let value = fetch_json(req_client, TITLE_GENERATORS_URL).await?;
    let arr = value
        .as_array()
        .ok_or_else(|| anyhow!("title_generators.json root is not an array"))?;

    let mut map = HashMap::new();
    for item in arr {
        if let (Some(engine), Some(key)) = (
            item.get("engine").and_then(Value::as_str),
            item.get("key").and_then(Value::as_str),
        ) {
            map.insert(engine.to_string(), key.to_string());
        }
    }
    Ok(map)
}

async fn fetch_text_models(
    req_client: &reqwest::Client,
    url: &str,
) -> Result<Vec<ModelInfo>, Error> {
    let models_value = fetch_json(req_client, url).await?;
    let arr = models_value
        .as_array()
        .ok_or_else(|| anyhow!("models json root is not an array for {url}"))?;
    parse_catalog_models_newest_first(arr, parse_text_model)
}

async fn fetch_image_models(
    req_client: &reqwest::Client,
    url: &str,
) -> Result<Vec<ModelInfo>, Error> {
    let models_value = fetch_json(req_client, url).await?;
    let arr = models_value
        .as_array()
        .ok_or_else(|| anyhow!("image models json root is not an array for {url}"))?;
    parse_catalog_models_newest_first(arr, parse_image_model)
}

fn parse_catalog_models_newest_first(
    values: &[Value],
    parser: fn(&Value) -> Result<ModelInfo, Error>,
) -> Result<Vec<ModelInfo>, Error> {
    let mut sorted = values.iter().collect::<Vec<_>>();
    sorted.sort_by(|left, right| {
        let left_date = left.get("launchDate").and_then(Value::as_str);
        let right_date = right.get("launchDate").and_then(Value::as_str);
        match (left_date, right_date) {
            (Some(left), Some(right)) => right.cmp(left),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
        .then_with(|| {
            let left_key = left.get("key").and_then(Value::as_str).unwrap_or_default();
            let right_key = right.get("key").and_then(Value::as_str).unwrap_or_default();
            left_key.cmp(right_key)
        })
    });
    sorted.into_iter().map(parser).collect()
}

async fn fetch_embed_models(
    req_client: &reqwest::Client,
    url: &str,
    provider_key: &str,
) -> Result<Vec<ModelInfo>, Error> {
    let value = fetch_json(req_client, url).await?;
    let arr = value
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("embed json has no 'models' array for {url}"))?;

    arr.iter()
        .map(|m| parse_embed_model(m, provider_key))
        .collect()
}

async fn fetch_json(req_client: &reqwest::Client, url: &str) -> Result<Value, Error> {
    let response = req_client.get(url).send().await?.error_for_status()?;
    let body = read_body_capped(response, MAX_CATALOG_DOCUMENT_BYTES).await?;
    Ok(serde_json::from_slice(&body)?)
}

async fn fetch_json_candidates(
    req_client: &reqwest::Client,
    urls: &[&str],
) -> Result<Value, Error> {
    let mut last_error = None;
    for url in urls {
        match fetch_json(req_client, url).await {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("no catalog URLs configured")))
}

struct ProviderStub {
    provider: ProviderInfo,
    text_url: Option<String>,
    image_url: Option<String>,
    embed_url: Option<String>,
    plugin_url: Option<String>,
}

fn parse_provider_stub(value: &Value) -> Result<ProviderStub, Error> {
    let key = get_str(value, "key")?;
    let name = get_str(value, "name")?;
    let icon = get_str(value, "icon")?;
    let icon_dark = get_str(value, "iconDark")?;
    let status = get_str(value, "status")?;

    let models_obj = value.get("models").and_then(Value::as_object);
    let get_url = |field: &str| -> Option<String> {
        models_obj
            .and_then(|m| m.get(field))
            .and_then(Value::as_str)
            .and_then(https_catalog_url)
    };

    Ok(ProviderStub {
        provider: ProviderInfo {
            key,
            name,
            icon,
            icon_dark,
            status,
            models: Vec::new(),
        },
        text_url: get_url("text"),
        image_url: get_url("image"),
        embed_url: get_url("embed"),
        plugin_url: value
            .pointer("/plugin/url")
            .and_then(Value::as_str)
            .and_then(https_catalog_url),
    })
}

fn https_catalog_url(url: &str) -> Option<String> {
    if url.starts_with("https://") {
        Some(url.to_string())
    } else {
        eprintln!("ignoring non-https catalog URL {url}");
        None
    }
}

pub(crate) fn parse_text_model(value: &Value) -> Result<ModelInfo, Error> {
    let key = get_str(value, "key")?;
    let name = get_str(value, "name")?;
    let engine = get_str(value, "engine")?;
    let (input_token_rate, output_token_rate, cached_input_token_rate, cache_creation_token_rate) =
        pricing_rates(value);
    let max_output_tokens = value
        .pointer("/contextWindow/output")
        .and_then(Value::as_i64)
        .map(|v| v as i32);
    let max_input_tokens = value
        .pointer("/contextWindow/input")
        .and_then(Value::as_i64)
        .map(|v| v as i32);

    let supports_vision = value
        .get("vision")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(ModelInfo {
        key,
        name,
        engine,
        model_type: ModelType::TextGenerator,
        specialty: catalog_specialty(value),
        summaries: catalog_summary(value),
        summary: None,
        recommended: catalog_recommended(value),
        r#default: crate::services::model_picker::catalog_default(value),
        starter: false,
        launch_date: crate::services::model_picker::catalog_launch_date(value),
        price_tier: None,
        comment: value
            .get("note")
            .and_then(Value::as_str)
            .map(str::to_string),
        input_token_rate,
        output_token_rate,
        image_input_token_rate: None,
        image_cached_input_token_rate: None,
        image_output_token_rate: None,
        cached_input_token_rate,
        cache_creation_token_rate,
        pricing_tiers: crate::services::model_pricing::catalog_tiers(value.get("pricingPer1M")),
        max_input_tokens,
        max_output_tokens,
        supports_streaming: true,
        supports_tools: true,
        supports_reasoning: value
            .get("reasoning")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_vision,
        supports_audio: value.get("audio").and_then(Value::as_bool).unwrap_or(false),
        supports_video: value.get("video").and_then(Value::as_bool).unwrap_or(false),
        supports_pdf_native: value
            .get("pdfNative")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_web_search: value
            .get("webSearch")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_multiple_images: multiple_images_support(value, supports_vision),
        max_images: value
            .get("maxImages")
            .and_then(Value::as_i64)
            .and_then(|count| i32::try_from(count).ok()),
        dimensions: None,
        price_per_image: None,
    })
}

// The catalog marks only exceptions. A vision model with no "supportsMultipleImages" entry takes
// several images per message, as nearly every provider does; clients block extra images only on an
// explicit false, so an unset entry must not be sent as false.
pub fn multiple_images_support(metadata: &Value, supports_vision: bool) -> bool {
    metadata
        .get("supportsMultipleImages")
        .and_then(Value::as_bool)
        .unwrap_or(supports_vision)
}

fn parse_image_model(value: &Value) -> Result<ModelInfo, Error> {
    let key = get_str(value, "key")?;
    let name = get_str(value, "name")?;
    let engine = get_str(value, "engine")?;
    let pricing = value.get("pricingPer1M");
    let input_token_rate = pricing.and_then(|p| p.get("input")).and_then(Value::as_f64);
    let output_token_rate = pricing
        .and_then(|p| p.get("output"))
        .and_then(Value::as_f64);
    let image_input_token_rate = pricing
        .and_then(|p| p.get("image_input"))
        .and_then(Value::as_f64);
    let image_output_token_rate = pricing
        .and_then(|p| p.get("image_output"))
        .and_then(Value::as_f64);
    let image_cached_input_token_rate = pricing
        .and_then(|p| p.get("image_cached_input"))
        .and_then(Value::as_f64);
    let supports_multiple_images = value
        .get("supportsMultipleImages")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(ModelInfo {
        key,
        name,
        engine,
        model_type: ModelType::ImageGenerator,
        specialty: catalog_specialty(value),
        summaries: catalog_summary(value),
        summary: None,
        recommended: catalog_recommended(value),
        r#default: crate::services::model_picker::catalog_default(value),
        starter: value
            .get("starter")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        launch_date: crate::services::model_picker::catalog_launch_date(value),
        price_tier: None,
        comment: value
            .get("note")
            .and_then(Value::as_str)
            .map(str::to_string),
        input_token_rate,
        output_token_rate,
        image_input_token_rate,
        image_cached_input_token_rate,
        image_output_token_rate,
        cached_input_token_rate: None,
        cache_creation_token_rate: None,
        pricing_tiers: Vec::new(),
        max_input_tokens: None,
        max_output_tokens: None,
        supports_streaming: false,
        supports_tools: false,
        supports_reasoning: false,
        supports_vision: false,
        supports_audio: false,
        supports_video: false,
        supports_pdf_native: false,
        supports_web_search: false,
        supports_multiple_images,
        max_images: None,
        dimensions: None,
        price_per_image: None,
    })
}

fn parse_embed_model(value: &Value, provider_key: &str) -> Result<ModelInfo, Error> {
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("embed model missing 'id'"))?;
    let dimensions = value
        .get("dimensions")
        .and_then(Value::as_i64)
        .map(|d| d as i32);
    let per_1m = value
        .get("pricing")
        .and_then(|p| p.get("per_1M_tokens"))
        .and_then(Value::as_f64);
    let max_input_tokens = value
        .get("max_tokens")
        .and_then(Value::as_i64)
        .map(|value| value as i32);

    Ok(ModelInfo {
        key: id.to_string(),
        name: id.to_string(),
        engine: provider_key.to_string(),
        model_type: ModelType::TextEmbedder,
        specialty: catalog_specialty(value),
        summaries: catalog_summary(value),
        summary: None,
        recommended: catalog_recommended(value),
        r#default: crate::services::model_picker::catalog_default(value),
        starter: false,
        launch_date: crate::services::model_picker::catalog_launch_date(value),
        price_tier: None,
        comment: value
            .get("notes")
            .and_then(Value::as_str)
            .map(str::to_string),
        input_token_rate: per_1m,
        output_token_rate: None,
        image_input_token_rate: None,
        image_cached_input_token_rate: None,
        image_output_token_rate: None,
        cached_input_token_rate: None,
        cache_creation_token_rate: None,
        pricing_tiers: Vec::new(),
        max_input_tokens,
        max_output_tokens: None,
        supports_streaming: false,
        supports_tools: false,
        supports_reasoning: false,
        supports_vision: false,
        supports_audio: false,
        supports_video: false,
        supports_pdf_native: false,
        supports_web_search: false,
        supports_multiple_images: false,
        max_images: None,
        dimensions,
        price_per_image: None,
    })
}

fn pricing_rates(value: &Value) -> (Option<f64>, Option<f64>, Option<f64>, Option<f64>) {
    let pricing = match value.get("pricingPer1M").and_then(Value::as_object) {
        Some(pricing) => pricing,
        None => return (None, None, None, None),
    };

    let input = pricing.get("input").and_then(Value::as_f64);
    let output = pricing.get("output").and_then(Value::as_f64);
    let cached_input = pricing.get("cached_input").and_then(Value::as_f64);
    let cache_creation = pricing.get("cached_input_creation").and_then(Value::as_f64);
    (input, output, cached_input, cache_creation)
}

fn get_str(value: &Value, field: &str) -> Result<String, Error> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("missing or invalid field {field}"))
}

#[cfg(test)]
mod tests {
    use axum::{Json, Router, routing::get};
    use serde_json::json;
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn shared_model_names_never_use_another_providers_prices_or_capabilities() {
        let provider = |engine: &str, rate: f64| {
            ProviderInfo {
            key: engine.into(), name: engine.into(), icon: String::new(), icon_dark: String::new(), status: "active".into(),
            models: vec![parse_text_model(&json!({"key": "shared-id", "name": "Shared Model", "engine": engine, "pricingPer1M": {"input": rate, "output": rate}})).expect("model")],
        }
        };
        let providers = vec![provider("first", 1.0), provider("second", 7.0)];
        for key in ["shared-id", "Shared Model"] {
            let found =
                find_provider_model(&providers, "SECOND", key).expect("second provider model");
            assert_eq!(found.engine, "second");
            assert_eq!(found.input_token_rate, Some(7.0));
        }
        assert!(find_provider_model(&providers, "unknown", "shared-id").is_none());
        assert!(find_provider_model(&providers, "second", "unknown").is_none());
    }

    #[tokio::test]
    async fn falls_back_to_legacy_catalog_path_during_rollout() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind catalog fixture");
        let base_url = format!("http://{}", listener.local_addr().expect("fixture address"));
        let router = Router::new().route(
            "/providers.json",
            get(|| async { Json(serde_json::json!([{"key": "fallback-provider"}])) }),
        );
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve catalog fixture");
        });

        let primary = format!("{base_url}/ai-providers.json");
        let fallback = format!("{base_url}/providers.json");
        let value = fetch_json_candidates(
            &reqwest::Client::new(),
            &[primary.as_str(), fallback.as_str()],
        )
        .await
        .expect("legacy catalog fallback");

        assert_eq!(value[0]["key"], "fallback-provider");
    }

    fn counted_load(
        starts: &Arc<std::sync::atomic::AtomicUsize>,
        result: Result<u32, &'static str>,
    ) -> BoxFuture<'static, Result<u32, Arc<Error>>> {
        starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async move { result.map_err(|error| Arc::new(anyhow!(error))) }.boxed()
    }

    #[tokio::test]
    async fn callers_during_a_download_share_it_instead_of_starting_another() {
        let flight = SingleFlight::new(Duration::from_secs(60));
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let started = starts.clone();
        let (first, first_joined) = flight.join_or_start(move || {
            started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                released.await.expect("release the download");
                Ok(7)
            }
            .boxed()
        });
        let (second, second_joined) = flight.join_or_start(|| counted_load(&starts, Ok(8)));
        release.send(()).expect("download is waiting");

        assert!(!first_joined && second_joined);
        assert_eq!(first.await.expect("first"), 7);
        assert_eq!(second.await.expect("second"), 7);
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_download_is_not_handed_to_later_callers() {
        let flight = SingleFlight::new(Duration::from_secs(60));
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (failed, _) = flight.join_or_start(|| counted_load(&starts, Err("catalog down")));
        assert!(failed.await.is_err());

        let (retry, joined) = flight.join_or_start(|| counted_load(&starts, Ok(9)));
        assert!(!joined);
        assert_eq!(retry.await.expect("retry"), 9);
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_download_older_than_the_join_window_is_not_joined() {
        let flight = SingleFlight::new(Duration::ZERO);
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (_stalled, _) = flight.join_or_start(|| {
            starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            futures_util::future::pending().boxed()
        });

        let (fresh, joined) = flight.join_or_start(|| counted_load(&starts, Ok(10)));
        assert!(!joined);
        assert_eq!(fresh.await.expect("fresh"), 10);
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn model_listing_does_not_send_the_streaming_flag() {
        let model =
            parse_text_model(&json!({"key": "m", "name": "M", "engine": "openai"})).unwrap();
        assert!(
            model.supports_streaming,
            "the flag stays available inside the server"
        );
        let sent = serde_json::to_value(&model).unwrap();
        assert!(sent.get("supports_streaming").is_none());
        assert_eq!(sent["supports_tools"], json!(true));
    }

    #[test]
    fn parses_text_catalog_capabilities_limits_and_pricing() {
        let model = parse_text_model(&json!({
            "key": "chat-1",
            "name": "Chat 1",
            "engine": "example",
            "note": "Reviewed model",
            "pricingPer1M": {"input": 0.25, "output": 1.5, "cached_input": 0.05},
            "vision": true,
            "audio": true,
            "webSearch": true,
            "contextWindow": {"input": 128000, "output": 8192}
        }))
        .unwrap();

        assert_eq!(model.model_type, ModelType::TextGenerator);
        assert_eq!(model.input_token_rate, Some(0.25));
        assert_eq!(model.cached_input_token_rate, Some(0.05));
        assert_eq!(model.max_input_tokens, Some(128000));
        assert_eq!(model.max_output_tokens, Some(8192));
        assert!(model.supports_vision);
        assert!(model.supports_audio);
        assert!(model.supports_web_search);
        assert_eq!(model.comment.as_deref(), Some("Reviewed model"));
    }

    #[test]
    fn video_support_comes_from_the_catalog_and_is_always_sent() {
        let video =
            parse_text_model(&json!({"key": "v", "name": "V", "engine": "gemini", "video": true}))
                .unwrap();
        assert!(video.supports_video);
        let silent =
            parse_text_model(&json!({"key": "s", "name": "S", "engine": "example"})).unwrap();
        assert!(!silent.supports_video);
        assert_eq!(
            serde_json::to_value(&silent).unwrap()["supports_video"],
            false
        );
    }

    #[test]
    fn vision_models_take_several_images_unless_the_catalog_says_otherwise() {
        let model = |extra: Value| {
            let mut value = json!({"key": "m", "name": "M", "engine": "example"});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            parse_text_model(&value).unwrap()
        };
        assert!(model(json!({"vision": true})).supports_multiple_images);
        assert!(!model(json!({})).supports_multiple_images);
        let single = model(json!({"vision": true, "supportsMultipleImages": false}));
        assert!(!single.supports_multiple_images);
        let capped = model(json!({"vision": true, "maxImages": 10}));
        assert_eq!(capped.max_images, Some(10));
        let sent = serde_json::to_value(model(json!({"vision": true}))).unwrap();
        assert_eq!(sent["supports_multiple_images"], json!(true));
    }

    #[test]
    fn catalog_models_are_sorted_newest_first_with_stable_ties() {
        let values = vec![
            json!({"key": "undated-z", "name": "Undated Z", "engine": "example"}),
            json!({"key": "same-b", "name": "Same B", "engine": "example", "launchDate": "2026-08"}),
            json!({"key": "older", "name": "Older", "engine": "example", "launchDate": "2025-12"}),
            json!({"key": "same-a", "name": "Same A", "engine": "example", "launchDate": "2026-08"}),
            json!({"key": "newest", "name": "Newest", "engine": "example", "launchDate": "2026-09-10"}),
            json!({"key": "undated-a", "name": "Undated A", "engine": "example"}),
        ];

        let models = parse_catalog_models_newest_first(&values, parse_text_model).unwrap();
        let keys = models
            .iter()
            .map(|model| model.key.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            keys,
            [
                "newest",
                "same-a",
                "same-b",
                "older",
                "undated-a",
                "undated-z"
            ]
        );
    }

    #[test]
    fn model_counts_cover_chat_and_image_models_but_not_embedders() {
        let model = |key: &str, model_type: ModelType| ModelInfo {
            model_type,
            ..parse_text_model(&json!({"key": key, "name": key, "engine": "acme"})).unwrap()
        };
        let cache = ProvidersCache {
            providers: vec![ProviderInfo {
                key: "Acme".to_string(),
                name: "Acme".to_string(),
                icon: String::new(),
                icon_dark: String::new(),
                status: "enabled".to_string(),
                models: vec![
                    model("chat", ModelType::TextGenerator),
                    model("image", ModelType::ImageGenerator),
                    model("embed", ModelType::TextEmbedder),
                ],
            }],
            models_by_key: HashMap::new(),
            title_model_by_engine: HashMap::new(),
            plugin_url_by_key: HashMap::new(),
            plugin_balance_by_key: HashMap::new(),
            picker: crate::services::model_picker::PickerMetadata::built_in(),
            fetched_at: Instant::now(),
        };
        assert_eq!(
            cache.selectable_model_counts(),
            HashMap::from([("acme".to_string(), 2)])
        );
    }

    #[test]
    fn parses_embedding_and_image_catalog_costs() {
        let embedding = parse_embed_model(
            &json!({
                "id": "embed-1",
                "dimensions": 1536,
                "max_tokens": 8192,
                "pricing": {"per_1M_tokens": 0.02},
                "notes": "Embedding model"
            }),
            "example",
        )
        .unwrap();
        let image = parse_image_model(&json!({
            "key": "image-1",
            "name": "Image 1",
            "engine": "example",
            "pricingPer1M": {
                "input": 2.0,
                "output": 8.0,
                "image_input": 2.5,
                "image_cached_input": 0.25,
                "image_output": 8.0
            },
            "supportsMultipleImages": true,
            "starter": true
        }))
        .unwrap();

        assert_eq!(embedding.model_type, ModelType::TextEmbedder);
        assert_eq!(embedding.dimensions, Some(1536));
        assert_eq!(embedding.max_input_tokens, Some(8192));
        assert_eq!(embedding.input_token_rate, Some(0.02));
        assert_eq!(image.model_type, ModelType::ImageGenerator);
        assert_eq!(image.image_input_token_rate, Some(2.5));
        assert_eq!(image.image_cached_input_token_rate, Some(0.25));
        assert_eq!(image.image_output_token_rate, Some(8.0));
        assert!(image.supports_multiple_images);
        assert!(image.starter && !image.r#default);
        assert!(
            serde_json::to_value(&image)
                .unwrap()
                .get("starter")
                .is_none()
        );
    }

    #[test]
    fn plugin_engines_take_their_icons_from_the_catalog_entry() {
        let provider = |key: &str, icon: &str| ProviderInfo {
            key: key.to_string(),
            name: key.to_string(),
            icon: icon.to_string(),
            icon_dark: format!("{icon}-dark"),
            status: "active".to_string(),
            models: Vec::new(),
        };
        let icons = provider_icons(&[provider("Grengin", "https://meta/grengin.svg")]);
        assert_eq!(
            icons.get("grengin"),
            Some(&(
                "https://meta/grengin.svg".to_string(),
                "https://meta/grengin.svg-dark".to_string()
            ))
        );
        assert!(icons.get("unknown").is_none());
    }
}
