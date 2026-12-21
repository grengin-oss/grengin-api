// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::{
    Client, Method, RequestBuilder, Response, StatusCode,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
    multipart::{Form, Part},
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{net::lookup_host, sync::Mutex};
use url::{Host, Url};

use crate::{
    AccountBalance, BalanceOperation, BalanceProvider, BalanceReport, BalanceResponseSpec,
    BodyEncoding, ChatMessage, ChatOperation, ChatProvider, ChatRequest, ChatRole, ChatSession,
    ContentPart, CredentialType, EmbeddingOperation, EmbeddingProvider, EmbeddingRequest,
    EmbeddingResult, GeneratedImage, HeaderValueSpec, HttpMethod, ImageBodyEncoding,
    ImageOperation, ImageProvider, ImageRequest, ImageResult, ManifestCapabilities, ManifestModel,
    MappingContext, ModelId, ModelListOperation, ModelProvider, ProviderCapabilities,
    ProviderDescriptor, ProviderError, ProviderEvent, ProviderEventStream, ProviderManifestV1,
    ProviderModel, ProviderPlugin, RequestSpec, SseDecoder, SseEventMapper, StructuredBodyEncoding,
    TokenUsage, ToolCall, ToolCallId, ToolResult, UsageMapping, capture_values, evaluate_mapping,
    evaluate_mapping_bounded, resolve_path,
    security::{
        SafeResolver, validate_destination_ip, validate_header_name, validate_provider_url,
    },
};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_BALANCE_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_BALANCE_ENTRIES: usize = 16;
const MAX_SSE_EVENT_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONFIGURATION_BYTES: usize = 1024 * 1024;
const MAX_IMAGE_COUNT: u8 = 16;
const MAX_AUTHORIZED_BODY_BYTES: usize = 32 * 1024 * 1024;
// Intermediate copies are bounded separately from the final wire payload.
const MAX_AUTHORIZED_MAPPING_BYTES: usize = 128 * 1024 * 1024;
const TRAILING_USAGE_GRACE: Duration = Duration::from_secs(2);
const MAX_TRAILING_USAGE_GRACE: Duration = Duration::from_secs(5);

/// API-owned authorization for a trusted destination. Implementations must reject every URL
/// outside their exact origin and operation allowlist before returning a bearer token.
/// Called for every dispatch, including cloned providers and tool continuations.
#[async_trait]
pub trait RequestAuthorization: Send + Sync {
    async fn authorize(&self, url: &Url) -> Result<String, ProviderError>;

    /// The destination rejected `bearer` before doing any work with the request.
    async fn reject(&self, _bearer: &str) {}
}

/// Percent-encodes everything except the RFC 3986 unreserved set, so a templated value can never
/// introduce URL structure while ordinary model ids such as `gpt-4.1-mini` survive intact.
const PATH_VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Clone)]
pub struct ProviderRuntimeConfig {
    pub base_url_override: Option<String>,
    pub configuration: Value,
    pub credentials: BTreeMap<String, String>,
    pub allow_insecure_http: bool,
    pub allow_private_network: bool,
    pub default_timeout_ms: u64,
    pub max_response_bytes: usize,
}

impl Default for ProviderRuntimeConfig {
    fn default() -> Self {
        Self {
            base_url_override: None,
            configuration: Value::Object(Default::default()),
            credentials: BTreeMap::new(),
            allow_insecure_http: false,
            allow_private_network: false,
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

impl fmt::Debug for ProviderRuntimeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderRuntimeConfig")
            .field("base_url_override", &self.base_url_override)
            .field(
                "configuration_keys",
                &self
                    .configuration
                    .as_object()
                    .map(|configuration| configuration.keys().collect::<Vec<_>>()),
            )
            .field(
                "credential_slots",
                &self.credentials.keys().collect::<Vec<_>>(),
            )
            .field("allow_insecure_http", &self.allow_insecure_http)
            .field("allow_private_network", &self.allow_private_network)
            .field("default_timeout_ms", &self.default_timeout_ms)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

#[derive(Clone)]
pub struct DeclarativeProvider {
    manifest: Arc<ProviderManifestV1>,
    descriptor: ProviderDescriptor,
    base_url: Url,
    client: Client,
    stream_client: Client,
    runtime: Arc<ProviderRuntimeConfig>,
    authorization: Option<Arc<dyn RequestAuthorization>>,
    includes_declared_models: bool,
}

/// Chooses how an operation's `timeoutMs` is enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestMode {
    /// Total deadline for the whole exchange; correct for responses read into memory.
    Buffered,
    /// Inactivity deadline only, so a long-running stream is not truncated mid-answer.
    Streaming,
}

impl DeclarativeProvider {
    pub fn new(
        manifest: ProviderManifestV1,
        runtime: ProviderRuntimeConfig,
    ) -> Result<Self, ProviderError> {
        Self::construct(manifest, runtime, None)
    }

    /// Reuse native serialization/parsing with API-owned destination authorization. Manifest
    /// headers and native credentials are never used, and secondary downloads are forbidden.
    pub fn new_authorized(
        manifest: ProviderManifestV1,
        runtime: ProviderRuntimeConfig,
        authorization: Arc<dyn RequestAuthorization>,
    ) -> Result<Self, ProviderError> {
        if !runtime.credentials.is_empty() {
            return Err(ProviderError::Configuration(
                "authorized providers must not receive native credentials".into(),
            ));
        }
        Self::construct(manifest, runtime, Some(authorization))
    }

    fn construct(
        manifest: ProviderManifestV1,
        runtime: ProviderRuntimeConfig,
        authorization: Option<Arc<dyn RequestAuthorization>>,
    ) -> Result<Self, ProviderError> {
        if !manifest.native_providers.is_empty() {
            return Err(ProviderError::Configuration(
                "provider packages must delegate to native operation manifests".into(),
            ));
        }
        manifest.validate()?;
        if authorization.is_none() {
            validate_credentials(&manifest, &runtime)?;
        }
        validate_configuration(&manifest, &runtime.configuration)?;

        let base_url = runtime
            .base_url_override
            .as_deref()
            .unwrap_or(&manifest.base_url);
        let mut base_url = Url::parse(base_url)
            .map_err(|error| ProviderError::Configuration(format!("invalid base URL: {error}")))?;
        validate_provider_url(
            &base_url,
            runtime.allow_insecure_http,
            runtime.allow_private_network,
        )?;
        if !base_url.path().ends_with('/') {
            let path = format!("{}/", base_url.path());
            base_url.set_path(&path);
        }

        let client_builder = || {
            let builder = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .dns_resolver(Arc::new(SafeResolver {
                    allow_private_network: runtime.allow_private_network,
                }));
            if authorization.is_some() {
                builder.retry(reqwest::retry::never())
            } else {
                builder
            }
        };
        let client = client_builder().build().map_err(ProviderError::from)?;
        // A chat stream stays open for as long as the model keeps talking, so its timeout has to
        // bound silence between chunks instead of the total exchange.
        let stream_timeout = Duration::from_millis(clamp_timeout(
            manifest
                .operations
                .chat_stream
                .as_ref()
                .and_then(|operation| operation.request.timeout_ms),
            runtime.default_timeout_ms,
        ));
        let stream_client = client_builder()
            .connect_timeout(stream_timeout)
            .read_timeout(stream_timeout)
            .build()
            .map_err(ProviderError::from)?;
        let descriptor = manifest.descriptor();

        Ok(Self {
            manifest: Arc::new(manifest),
            descriptor,
            base_url,
            client,
            stream_client,
            runtime: Arc::new(runtime),
            authorization,
            includes_declared_models: false,
        })
    }

    pub fn with_declared_models(mut self) -> Self {
        self.includes_declared_models = true;
        self
    }

    pub fn manifest(&self) -> &ProviderManifestV1 {
        &self.manifest
    }

    /// Resolves an operation's timeout, treating the operator's runtime setting as a **ceiling**
    /// rather than a default. A provider manifest is operator-supplied but not necessarily
    /// operator-audited, so it may ask for a shorter deadline and never a longer one.
    fn timeout_for(&self, spec: &RequestSpec) -> Duration {
        Duration::from_millis(clamp_timeout(
            spec.timeout_ms,
            self.runtime.default_timeout_ms,
        ))
    }

    /// Resolves an operation's response cap, again bounded by the operator's setting so a manifest
    /// cannot raise its own memory budget.
    fn response_limit_for(&self, spec: &RequestSpec) -> usize {
        spec.max_response_bytes
            .unwrap_or(self.runtime.max_response_bytes)
            .min(self.runtime.max_response_bytes)
    }

    async fn prepare_request<T: Serialize>(
        &self,
        base: &Url,
        spec: &RequestSpec,
        request: &T,
        session: &Value,
        mode: RequestMode,
    ) -> Result<(RequestBuilder, Option<String>), ProviderError> {
        let context = MappingContext::for_request(request, &self.runtime.configuration, session)?;
        let path = render_template(&spec.path, &context)?;
        let mut url = base.join(path.trim_start_matches('/')).map_err(|error| {
            ProviderError::UrlNotAllowed(format!("invalid operation path: {error}"))
        })?;
        ensure_within_base(base, &url)?;

        let mut mapped_query = Vec::new();
        for (name, mapping) in &spec.query {
            let value = evaluate_mapping(mapping, &context, &self.manifest.mappings)?;
            append_query_value(&mut mapped_query, name, &value)?;
        }
        if !mapped_query.is_empty() {
            let mut query = url.query_pairs_mut();
            for (name, value) in mapped_query {
                query.append_pair(&name, &value);
            }
        }
        let mut token_used = None;
        let bearer = if let Some(authorization) = &self.authorization {
            if url.query().is_some()
                && !(mode == RequestMode::Streaming && url.query() == Some("alt=sse"))
            {
                return Err(ProviderError::UrlNotAllowed(
                    "authorized requests permit only the streaming alt=sse query".into(),
                ));
            }
            if !matches!(
                (spec.method, spec.body_encoding),
                (HttpMethod::Get, BodyEncoding::None)
                    | (
                        HttpMethod::Post,
                        BodyEncoding::Json | BodyEncoding::Multipart
                    )
            ) {
                return Err(ProviderError::Configuration(
                    "authorized requests require GET without a body or JSON/multipart POST".into(),
                ));
            }
            let token = authorization.authorize(&url).await?;
            if token.trim().is_empty() {
                return Err(ProviderError::Configuration(
                    "authorization returned an empty bearer token".into(),
                ));
            }
            let mut header = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                ProviderError::Configuration(
                    "authorization returned an invalid bearer token".into(),
                )
            })?;
            header.set_sensitive(true);
            token_used = Some(token);
            Some(header)
        } else {
            None
        };
        self.validate_destination(&url)
            .await
            .map_err(|error| dispatch_error(error, self.authorization.is_some()))?;

        let method = match spec.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
            HttpMethod::Put => Method::PUT,
            HttpMethod::Patch => Method::PATCH,
        };
        let mut builder = match mode {
            RequestMode::Buffered => self
                .client
                .request(method, url)
                .timeout(self.timeout_for(spec)),
            RequestMode::Streaming => self.stream_client.request(method, url),
        };

        if let Some(bearer) = bearer {
            builder = builder.header(AUTHORIZATION, bearer).header(
                ACCEPT,
                if mode == RequestMode::Streaming {
                    "text/event-stream"
                } else {
                    "application/json"
                },
            );
        } else {
            for (name, value) in &spec.headers {
                validate_header_name(name)?;
                let name = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| ProviderError::HeaderNotAllowed(name.clone()))?;
                let value = self.resolve_header(value, &context)?;
                let value = HeaderValue::from_str(&value).map_err(|_| {
                    ProviderError::HeaderNotAllowed(
                        "provider header contains invalid bytes".to_string(),
                    )
                })?;
                builder = builder.header(name, value);
            }
        }

        let body = spec
            .body
            .as_ref()
            .map(|mapping| {
                if self.authorization.is_some() {
                    evaluate_mapping_bounded(
                        mapping,
                        &context,
                        &self.manifest.mappings,
                        1_000_000,
                        MAX_AUTHORIZED_MAPPING_BYTES,
                    )
                } else {
                    evaluate_mapping(mapping, &context, &self.manifest.mappings)
                }
            })
            .transpose()?;
        if self.authorization.is_some() {
            let encoded = bounded_json(&body, MAX_AUTHORIZED_BODY_BYTES)?;
            if matches!(spec.body_encoding, BodyEncoding::Json) && body.is_some() {
                return Ok((
                    builder
                        .header(CONTENT_TYPE, "application/json")
                        .body(encoded),
                    token_used,
                ));
            }
        }
        builder = apply_body(builder, spec.body_encoding, body)?;
        Ok((builder, token_used))
    }

    /// Sends the request and checks its status. An authorized request the gateway refuses with
    /// `invalid_connection_grant` was refused before any upstream dispatch, so it is sent once
    /// more with a new grant; no other failure is ever replayed.
    async fn dispatch<T: Serialize>(
        &self,
        base: &Url,
        spec: &RequestSpec,
        request: &T,
        session: &Value,
        mode: RequestMode,
    ) -> Result<Response, ProviderError> {
        let authorized = self.authorization.is_some();
        let mut retried = false;
        loop {
            let (builder, token) = self
                .prepare_request(base, spec, request, session, mode)
                .await?;
            let response = builder
                .send()
                .await
                .map_err(|error| dispatch_error(error.into(), authorized))?;
            if let (Some(authorization), Some(token)) = (&self.authorization, token) {
                if response.status() == StatusCode::UNAUTHORIZED {
                    let body = read_limited(response, MAX_ERROR_BODY_BYTES)
                        .await
                        .unwrap_or_default();
                    if gateway_error_type(&body).as_deref() == Some("invalid_connection_grant") {
                        authorization.reject(&token).await;
                        if !retried {
                            retried = true;
                            continue;
                        }
                    }
                    return Err(dispatch_error(
                        ProviderError::HttpStatus {
                            status: StatusCode::UNAUTHORIZED.as_u16(),
                            message: "Unauthorized".into(),
                        },
                        true,
                    ));
                }
            }
            return ensure_success(response)
                .await
                .map_err(|error| dispatch_error(error, authorized));
        }
    }

    fn resolve_header(
        &self,
        spec: &HeaderValueSpec,
        context: &MappingContext,
    ) -> Result<String, ProviderError> {
        match spec {
            HeaderValueSpec::Text(value) => Ok(value.clone()),
            HeaderValueSpec::Literal(spec) => Ok(spec.literal.clone()),
            HeaderValueSpec::Secret(spec) => {
                let value = self
                    .runtime
                    .credentials
                    .get(&spec.secret)
                    .ok_or_else(|| ProviderError::MissingCredential(spec.secret.clone()))?;
                Ok(format!("{}{value}{}", spec.prefix, spec.suffix))
            }
            HeaderValueSpec::Mapping(spec) => {
                let value = evaluate_mapping(&spec.mapping, context, &self.manifest.mappings)?;
                scalar_to_string(&value, "header mapping")
            }
        }
    }

    async fn validate_destination(&self, url: &Url) -> Result<(), ProviderError> {
        validate_provider_url(
            url,
            self.runtime.allow_insecure_http,
            self.runtime.allow_private_network,
        )?;
        // validate_provider_url already checked literal addresses, and only names need DNS.
        let Some(Host::Domain(host)) = url.host() else {
            return Ok(());
        };
        let port = url.port_or_known_default().ok_or_else(|| {
            ProviderError::UrlNotAllowed("provider URL has no destination port".to_string())
        })?;
        let addresses = lookup_host((host, port)).await.map_err(|error| {
            ProviderError::Transport(format!("could not resolve provider host: {error}"))
        })?;
        let mut resolved = false;
        for address in addresses {
            resolved = true;
            validate_destination_ip(address.ip(), self.runtime.allow_private_network)?;
        }
        if !resolved {
            return Err(ProviderError::Transport(
                "provider host resolved to no addresses".to_string(),
            ));
        }
        Ok(())
    }

    async fn send_buffered<T: Serialize>(
        &self,
        spec: &RequestSpec,
        request: &T,
        session: &Value,
    ) -> Result<(HeaderMap, Vec<u8>), ProviderError> {
        let response = self
            .dispatch(
                &self.base_url,
                spec,
                request,
                session,
                RequestMode::Buffered,
            )
            .await?;
        let headers = response.headers().clone();
        let bytes = read_limited(response, self.response_limit_for(spec))
            .await
            .map_err(|error| dispatch_error(error, self.authorization.is_some()))?;
        Ok((headers, bytes))
    }

    async fn stream_chat_response(
        &self,
        operation: ChatOperation,
        request: ChatRequest,
        session: Value,
        observed: Arc<Mutex<ObservedToolCalls>>,
    ) -> Result<ProviderEventStream, ProviderError> {
        let response = self
            .dispatch(
                &self.base_url,
                &operation.request,
                &request,
                &session,
                RequestMode::Streaming,
            )
            .await?;
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        // Some compatible gateways omit this header; the bounded SSE decoder still
        // validates framing and event payloads before emitting canonical events.
        if !content_type.is_empty()
            && !content_type
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        {
            return Err(ProviderError::ResponseMapping(format!(
                "chat response must be text/event-stream, got {content_type}"
            )));
        }

        let response_limit = self.response_limit_for(&operation.request);
        let trailing_grace = (if operation.response.done_data.is_some() {
            MAX_TRAILING_USAGE_GRACE
        } else {
            TRAILING_USAGE_GRACE
        })
        .min(
            self.timeout_for(&operation.request)
                .saturating_sub(Duration::from_millis(10)),
        );
        let mut mapper = SseEventMapper::new(operation.response.clone());
        let captures = operation.continuation.captures.clone();
        let authorized = self.authorization.is_some();
        let stream = async_stream::try_stream! {
            let mut body = response.bytes_stream();
            let mut decoder = SseDecoder::new(MAX_SSE_EVENT_BYTES.min(response_limit));
            let mut total = 0usize;
            let mut drained = false;
            let mut trailing_deadline = None;
            while !drained {
                let next = if let Some(deadline) = trailing_deadline {
                    match tokio::time::timeout_at(deadline, body.next()).await {
                        Ok(next) => next,
                        Err(_) => break,
                    }
                } else {
                    body.next().await
                };
                let at_end = next.is_none();
                match next {
                    Some(chunk) => {
                        let chunk = chunk.map_err(ProviderError::from)?;
                        total = total.saturating_add(chunk.len());
                        if total > response_limit {
                            Err(ProviderError::ResponseTooLarge)?;
                        }
                        decoder.feed(&chunk);
                    }
                    None => drained = true,
                }
                // Events are decoded one at a time, so a done marker ends the stream before any
                // bytes after it in the same chunk are read.
                let mut tail = std::collections::VecDeque::new();
                let mut tail_loaded = false;
                loop {
                    let event = match decoder.next_event()? {
                        Some(event) => event,
                        None if at_end && !tail_loaded => {
                            tail_loaded = true;
                            tail.extend(decoder.finish()?);
                            match tail.pop_front() {
                                Some(event) => event,
                                None => break,
                            }
                        }
                        None => match tail.pop_front() {
                            Some(event) => event,
                            None => break,
                        },
                    };
                    let final_marker = operation.response.done_data.as_deref() == Some(event.data.trim());
                    if !final_marker {
                        let data = mapper.decode_data(&event)?;
                        observed.lock().await.captures.extend(capture_values(&captures, &data));
                    }
                    let mapped_events = mapper.map(&event)?;
                    // Preserve late usage, but never let heartbeat traffic extend the tail forever.
                    if mapper.is_completed() && trailing_deadline.is_none() {
                        trailing_deadline = Some(tokio::time::Instant::now() + trailing_grace);
                    }
                    for mapped in mapped_events {
                        if authorized && matches!(mapped, ProviderEvent::Error { .. }) {
                            Err(ProviderError::ResponseMapping("authorized provider stream failed".into()))?;
                        }
                        observed.lock().await.record(&mapped)?;
                        yield mapped;
                    }
                    if final_marker {
                        drained = true;
                        break;
                    }
                }
            }
            if !mapper.is_completed() {
                Err(ProviderError::StreamEnded)?;
            }
        };
        Ok(Box::pin(stream.map(move |result| {
            result.map_err(|error| dispatch_error(error, authorized))
        })))
    }
}

impl ProviderPlugin for DeclarativeProvider {
    fn includes_declared_models(&self) -> bool {
        self.includes_declared_models
    }

    fn descriptor(&self) -> &ProviderDescriptor {
        &self.descriptor
    }

    fn chat(&self) -> Option<&dyn ChatProvider> {
        self.manifest
            .operations
            .chat_stream
            .as_ref()
            .map(|_| self as _)
    }

    fn embeddings(&self) -> Option<&dyn EmbeddingProvider> {
        self.manifest
            .operations
            .embeddings
            .as_ref()
            .map(|_| self as _)
    }

    fn images(&self) -> Option<&dyn ImageProvider> {
        (self.manifest.operations.image_generation.is_some()
            || self.manifest.operations.image_edit.is_some())
        .then_some(self as _)
    }

    fn models(&self) -> Option<&dyn ModelProvider> {
        if self.manifest.operations.list_models.is_some() || !self.manifest.models.is_empty() {
            Some(self)
        } else {
            None
        }
    }

    // An API-authorized provider has no credential of its own, so it has no account to read.
    fn balance(&self) -> Option<&dyn BalanceProvider> {
        (self.manifest.operations.balance.is_some() && self.authorization.is_none())
            .then_some(self as _)
    }
}

#[async_trait]
impl BalanceProvider for DeclarativeProvider {
    async fn balance(&self) -> Result<BalanceReport, ProviderError> {
        let operation = self
            .manifest
            .operations
            .balance
            .as_ref()
            .filter(|_| self.authorization.is_none())
            .ok_or(ProviderError::UnsupportedCapability("balance"))?;
        match self.read_balance(operation).await {
            Err(ProviderError::HttpStatus {
                status: 401 | 403, ..
            }) if operation.on_refused.is_some() => {
                let fallback = operation.on_refused.as_deref().unwrap_or(operation);
                self.read_balance(fallback).await
            }
            result => result,
        }
    }
}

impl DeclarativeProvider {
    async fn read_balance(
        &self,
        operation: &BalanceOperation,
    ) -> Result<BalanceReport, ProviderError> {
        let base = if operation.from_origin {
            let mut origin = self.base_url.clone();
            origin.set_path("/");
            origin
        } else {
            self.base_url.clone()
        };
        let response = self
            .dispatch(
                &base,
                &operation.request,
                &Value::Null,
                &Value::Null,
                RequestMode::Buffered,
            )
            .await?;
        let limit = operation
            .request
            .max_response_bytes
            .unwrap_or(MAX_BALANCE_RESPONSE_BYTES)
            .min(MAX_BALANCE_RESPONSE_BYTES);
        let bytes = read_limited(response, limit).await?;
        decode_balance(
            &operation.response,
            &bytes,
            self.base_url.host_str().unwrap_or_default(),
        )
    }
}

fn decode_balance(
    spec: &BalanceResponseSpec,
    bytes: &[u8],
    host: &str,
) -> Result<BalanceReport, ProviderError> {
    let root = decode_structured(spec.body_encoding, bytes)?;
    let entries: Vec<&Value> = match spec.balances_pointer.as_deref() {
        Some(pointer) => select_array(&root, Some(pointer), "balances")?
            .iter()
            .take(MAX_BALANCE_ENTRIES)
            .collect(),
        None => vec![&root],
    };
    let host_currency = spec.currency_by_host.get(&host.to_ascii_lowercase());
    let balances = entries
        .into_iter()
        .map(|entry| {
            let currency = match spec.currency_pointer.as_deref() {
                Some(pointer) => select(entry, pointer)
                    .and_then(Value::as_str)
                    .map(|code| code.trim().to_ascii_uppercase())
                    .filter(|code| crate::manifest::is_currency_code(code)),
                None => None,
            }
            .or_else(|| host_currency.cloned())
            .or_else(|| spec.currency.clone())
            .ok_or_else(|| ProviderError::ResponseMapping("balance has no currency".into()))?;
            let amount = |pointer: &Option<String>, label: &str| {
                pointer
                    .as_deref()
                    .and_then(|pointer| select(entry, pointer))
                    .and_then(amount_micros)
                    .ok_or_else(|| {
                        ProviderError::ResponseMapping(format!("balance {label} is not an amount"))
                    })
            };
            let available_micros = if spec.available_pointer.is_some() {
                amount(&spec.available_pointer, "available")?
            } else {
                amount(&spec.total_pointer, "total")?
                    .checked_sub(amount(&spec.used_pointer, "used")?)
                    .ok_or_else(|| ProviderError::ResponseMapping("balance overflow".into()))?
            };
            let granted_micros = spec
                .granted_pointer
                .as_deref()
                .and_then(|pointer| select(entry, pointer))
                .and_then(amount_micros);
            Ok(AccountBalance {
                currency,
                available_micros,
                granted_micros,
            })
        })
        .collect::<Result<Vec<_>, ProviderError>>()?;
    let can_use = match spec.can_use_pointer.as_deref() {
        Some(pointer) => select(&root, pointer).and_then(Value::as_bool),
        None if balances.is_empty() => None,
        None => Some(balances.iter().any(|balance| balance.available_micros > 0)),
    };
    Ok(BalanceReport {
        balances,
        can_use,
        top_up_url: spec.top_up_url.clone(),
    })
}

// Providers send amounts as JSON numbers or decimal strings.
fn amount_micros(value: &Value) -> Option<i64> {
    let amount = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    let scaled = (amount * 1_000_000.0).round();
    (scaled.is_finite() && scaled.abs() < i64::MAX as f64).then_some(scaled as i64)
}

#[async_trait]
impl ChatProvider for DeclarativeProvider {
    async fn start(&self, request: ChatRequest) -> Result<Box<dyn ChatSession>, ProviderError> {
        let capabilities = self
            .descriptor
            .capabilities
            .chat
            .as_ref()
            .ok_or(ProviderError::UnsupportedCapability("chat"))?;
        validate_chat_request(&request, capabilities)?;
        validate_model_chat_request(
            &request,
            self.manifest
                .models
                .iter()
                .find(|model| model.id == request.model.as_str()),
        )?;
        Ok(Box::new(DeclarativeChatSession {
            provider: self.clone(),
            request,
            tool_round: 0,
            observed: Arc::new(Mutex::new(ObservedToolCalls::default())),
        }))
    }
}

struct DeclarativeChatSession {
    provider: DeclarativeProvider,
    request: ChatRequest,
    tool_round: u8,
    observed: Arc<Mutex<ObservedToolCalls>>,
}

#[async_trait]
impl ChatSession for DeclarativeChatSession {
    async fn stream(&mut self) -> Result<ProviderEventStream, ProviderError> {
        self.send_stream().await
    }

    async fn continue_with_tools(
        &mut self,
        results: Vec<ToolResult>,
    ) -> Result<ProviderEventStream, ProviderError> {
        let operation = self
            .provider
            .manifest
            .operations
            .chat_stream
            .as_ref()
            .ok_or(ProviderError::UnsupportedCapability("chat"))?;
        if self.tool_round >= operation.continuation.max_tool_rounds {
            return Err(ProviderError::Configuration(format!(
                "provider exceeded {} tool continuation rounds",
                operation.continuation.max_tool_rounds
            )));
        }
        let (calls, text) = {
            let mut observed = self.observed.lock().await;
            (observed.take_calls()?, observed.take_text())
        };
        if calls.is_empty() {
            return Err(ProviderError::ResponseMapping(
                "tool continuation was requested before the provider emitted tool calls"
                    .to_string(),
            ));
        }
        validate_tool_results(&calls, &results)?;
        if !calls.is_empty() {
            // The assistant's own words belong in the replayed turn: providers that validate
            // history (Anthropic in particular) reject a turn whose content was silently dropped,
            // and models that narrate before calling a tool otherwise lose that context.
            self.request.messages.push(ChatMessage {
                role: ChatRole::Assistant,
                content: if text.is_empty() {
                    Vec::new()
                } else {
                    vec![ContentPart::Text { text }]
                },
                tool_calls: calls,
                tool_result: None,
            });
        }
        for result in results {
            self.request.messages.push(ChatMessage {
                role: ChatRole::Tool,
                content: Vec::new(),
                tool_calls: Vec::new(),
                tool_result: Some(result),
            });
        }
        // A forced tool is satisfied once it has run; forcing it again on every round would call it
        // until the round limit and never let the model answer.
        if matches!(
            self.request.tool_choice,
            Some(crate::ToolChoice::Named(_) | crate::ToolChoice::Required)
        ) {
            self.request.tool_choice = Some(crate::ToolChoice::Auto);
        }
        self.tool_round += 1;
        self.send_stream().await
    }
}

fn validate_tool_results(calls: &[ToolCall], results: &[ToolResult]) -> Result<(), ProviderError> {
    if calls.len() != results.len() {
        return Err(ProviderError::Configuration(format!(
            "tool continuation requires exactly {} results, received {}",
            calls.len(),
            results.len()
        )));
    }
    let expected = calls
        .iter()
        .map(|call| (&call.id, call.name.as_str()))
        .collect::<BTreeMap<_, _>>();
    let mut seen = BTreeSet::new();
    for result in results {
        let expected_name = expected.get(&result.call_id).ok_or_else(|| {
            ProviderError::Configuration(format!(
                "tool result references unknown call {}",
                result.call_id
            ))
        })?;
        if !seen.insert(&result.call_id) {
            return Err(ProviderError::Configuration(format!(
                "tool result for call {} was supplied more than once",
                result.call_id
            )));
        }
        if result.name != *expected_name {
            return Err(ProviderError::Configuration(format!(
                "tool result for call {} names {}, expected {}",
                result.call_id, result.name, expected_name
            )));
        }
    }
    Ok(())
}

impl DeclarativeChatSession {
    async fn send_stream(&self) -> Result<ProviderEventStream, ProviderError> {
        let operation = self
            .provider
            .manifest
            .operations
            .chat_stream
            .clone()
            .ok_or(ProviderError::UnsupportedCapability("chat"))?;
        let observed = self.observed.lock().await;
        let session = json!({
            "toolRound": self.tool_round,
            "captures": observed.captures.clone(),
        });
        drop(observed);
        self.provider
            .stream_chat_response(
                operation,
                self.request.clone(),
                session,
                self.observed.clone(),
            )
            .await
    }
}

#[derive(Default)]
struct ObservedToolCalls {
    calls: BTreeMap<ToolCallId, PartialToolCall>,
    captures: BTreeMap<String, Value>,
    /// Assistant text seen in the current round, replayed with the tool calls it accompanied.
    text: String,
}

#[derive(Default)]
struct PartialToolCall {
    name: String,
    index: u32,
    arguments: String,
    completed: bool,
}

impl ObservedToolCalls {
    fn record(&mut self, event: &ProviderEvent) -> Result<(), ProviderError> {
        match event {
            ProviderEvent::TextDelta { text } => self.text.push_str(text),
            ProviderEvent::ToolCallStart { id, name, index } => {
                if self.calls.contains_key(id) {
                    return Err(ProviderError::ResponseMapping(format!(
                        "provider emitted duplicate tool call id {id}"
                    )));
                }
                self.calls.insert(
                    id.clone(),
                    PartialToolCall {
                        name: name.clone(),
                        index: *index,
                        arguments: String::new(),
                        completed: false,
                    },
                );
            }
            ProviderEvent::ToolArgumentsDelta { id, fragment } => {
                let call = self.calls.get_mut(id).ok_or_else(|| {
                    ProviderError::ResponseMapping(format!(
                        "provider emitted arguments before tool call {id} started"
                    ))
                })?;
                if call.completed {
                    return Err(ProviderError::ResponseMapping(format!(
                        "provider emitted arguments after tool call {id} completed"
                    )));
                }
                call.arguments.push_str(fragment);
            }
            ProviderEvent::ToolCallEnd { id } => {
                let call = self.calls.get_mut(id).ok_or_else(|| {
                    ProviderError::ResponseMapping(format!(
                        "provider completed unknown tool call {id}"
                    ))
                })?;
                if call.completed {
                    return Err(ProviderError::ResponseMapping(format!(
                        "provider completed tool call {id} more than once"
                    )));
                }
                call.completed = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn take_text(&mut self) -> String {
        std::mem::take(&mut self.text)
    }

    fn take_calls(&mut self) -> Result<Vec<ToolCall>, ProviderError> {
        let mut calls = std::mem::take(&mut self.calls)
            .into_iter()
            .map(|(id, call)| {
                if !call.completed {
                    return Err(ProviderError::ResponseMapping(format!(
                        "tool call {id} did not complete"
                    )));
                }
                let arguments = if call.arguments.trim().is_empty() {
                    Value::Object(Default::default())
                } else {
                    serde_json::from_str(&call.arguments).map_err(|error| {
                        ProviderError::ResponseMapping(format!(
                            "tool call {id} arguments are not valid JSON: {error}"
                        ))
                    })?
                };
                Ok(ToolCall {
                    id,
                    name: call.name,
                    arguments,
                    index: Some(call.index),
                })
            })
            .collect::<Result<Vec<_>, ProviderError>>()?;
        calls.sort_by_key(|call| call.index.unwrap_or_default());
        Ok(calls)
    }
}

#[async_trait]
impl EmbeddingProvider for DeclarativeProvider {
    async fn embed(&self, request: EmbeddingRequest) -> Result<EmbeddingResult, ProviderError> {
        let operation = self
            .manifest
            .operations
            .embeddings
            .as_ref()
            .ok_or(ProviderError::UnsupportedCapability("embeddings"))?;
        if request.inputs.is_empty() {
            return Err(ProviderError::Configuration(
                "embedding request must contain at least one input".to_string(),
            ));
        }
        if request.inputs.len() > operation.max_batch_size {
            return Err(ProviderError::Configuration(format!(
                "embedding batch contains {} inputs; provider limit is {}",
                request.inputs.len(),
                operation.max_batch_size
            )));
        }
        if request.dimensions == Some(0) {
            return Err(ProviderError::Configuration(
                "embedding dimensions must be greater than zero".to_string(),
            ));
        }
        let (_, bytes) = self
            .send_buffered(&operation.request, &request, &Value::Null)
            .await?;
        decode_embeddings(operation, &request, &bytes)
    }
}

#[async_trait]
impl ImageProvider for DeclarativeProvider {
    async fn generate(&self, request: ImageRequest) -> Result<ImageResult, ProviderError> {
        let operation = if request.input_images.is_empty() {
            self.manifest.operations.image_generation.as_ref().ok_or(
                ProviderError::UnsupportedCapability("text_to_image_generation"),
            )?
        } else {
            self.manifest
                .operations
                .image_edit
                .as_ref()
                .or(self.manifest.operations.image_generation.as_ref())
                .ok_or(ProviderError::UnsupportedCapability("image_edit"))?
        };
        if request.count == 0 {
            return Err(ProviderError::Configuration(
                "image request must ask for at least one image".to_string(),
            ));
        }
        if request.count > MAX_IMAGE_COUNT {
            return Err(ProviderError::Configuration(format!(
                "image request count exceeds the host limit of {MAX_IMAGE_COUNT}"
            )));
        }
        if request.input_images.len() > usize::from(MAX_IMAGE_COUNT) {
            return Err(ProviderError::Configuration(format!(
                "image request contains more than {MAX_IMAGE_COUNT} input images"
            )));
        }
        let (headers, bytes) = self
            .send_buffered(&operation.request, &request, &Value::Null)
            .await?;
        match operation.response.body_encoding {
            ImageBodyEncoding::Binary => {
                let media_type = headers
                    .get(CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.split(';').next())
                    .unwrap_or("application/octet-stream")
                    .to_string();
                validate_image_media_type(&media_type)?;
                if request.count != 1 {
                    return Err(ProviderError::ResponseMapping(format!(
                        "binary image operation returned one image for requested count {}",
                        request.count
                    )));
                }
                if bytes.is_empty() {
                    return Err(ProviderError::ResponseMapping(
                        "provider returned an empty image".to_string(),
                    ));
                }
                Ok(ImageResult {
                    images: vec![GeneratedImage { bytes, media_type }],
                    usage: None,
                })
            }
            ImageBodyEncoding::Json => {
                self.decode_json_images(operation, request.count, &bytes)
                    .await
            }
        }
    }
}

impl DeclarativeProvider {
    async fn decode_json_images(
        &self,
        operation: &ImageOperation,
        expected_count: u8,
        bytes: &[u8],
    ) -> Result<ImageResult, ProviderError> {
        let root: Value = serde_json::from_slice(bytes)?;
        let usage = operation
            .response
            .usage
            .as_ref()
            .map(|usage| map_usage(&root, usage))
            .transpose()?;
        match self.decode_images(operation, expected_count, &root).await {
            Ok(images) => Ok(ImageResult { images, usage }),
            Err(error) => Err(match usage {
                Some(usage) if usage != TokenUsage::default() => ProviderError::Billed {
                    usage,
                    error: Box::new(error),
                },
                _ => error,
            }),
        }
    }

    async fn decode_images(
        &self,
        operation: &ImageOperation,
        expected_count: u8,
        root: &Value,
    ) -> Result<Vec<GeneratedImage>, ProviderError> {
        let items = select_array(root, operation.response.images_pointer.as_deref(), "images")?;
        let mut budget =
            ImageBudget::new(expected_count, self.response_limit_for(&operation.request));
        let mut images = Vec::new();
        for item in items {
            let encoded = operation
                .response
                .base64_pointer
                .as_deref()
                .and_then(|pointer| select(item, pointer))
                .and_then(Value::as_str);
            let link = operation
                .response
                .url_pointer
                .as_deref()
                .and_then(|pointer| select(item, pointer))
                .and_then(Value::as_str);
            // Some providers return text and image parts in the same array (Gemini's
            // generateContent response is one example). Non-image parts are not malformed image
            // data, so ignore them and let the final count check catch missing output images.
            if encoded.is_none() && link.is_none() {
                continue;
            }
            budget.admit(images.len())?;
            let media_type = operation
                .response
                .media_type_pointer
                .as_deref()
                .and_then(|pointer| select(item, pointer))
                .and_then(Value::as_str)
                .or(operation.response.default_media_type.as_deref())
                .unwrap_or("image/png")
                .to_string();
            validate_image_media_type(&media_type)?;
            if let Some(encoded) = encoded {
                budget.admit_encoded(encoded)?;
                let bytes = STANDARD.decode(encoded).map_err(|error| {
                    ProviderError::ResponseMapping(format!(
                        "provider image is not valid base64: {error}"
                    ))
                })?;
                if bytes.is_empty() {
                    return Err(ProviderError::ResponseMapping(
                        "provider returned an empty image".to_string(),
                    ));
                }
                budget.charge(bytes.len())?;
                images.push(GeneratedImage { bytes, media_type });
                continue;
            }
            let Some(value) = link else {
                continue;
            };
            if self.authorization.is_some() {
                return Err(ProviderError::UrlNotAllowed(
                    "authorized providers require inline image responses".into(),
                ));
            }
            let url = Url::parse(value).map_err(|error| {
                ProviderError::ResponseMapping(format!("invalid image URL: {error}"))
            })?;
            if url.scheme() != "https" {
                return Err(ProviderError::UrlNotAllowed(
                    "generated image downloads require HTTPS".to_string(),
                ));
            }
            self.validate_destination(&url).await?;
            let request = self
                .client
                .get(url)
                .timeout(self.timeout_for(&operation.request));
            let response = ensure_success(request.send().await?).await?;
            let headers = response.headers().clone();
            let bytes = read_limited(response, budget.remaining).await?;
            if bytes.is_empty() {
                return Err(ProviderError::ResponseMapping(
                    "provider returned an empty image".to_string(),
                ));
            }
            budget.charge(bytes.len())?;
            let media_type = headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .unwrap_or(&media_type)
                .to_string();
            validate_image_media_type(&media_type)?;
            images.push(GeneratedImage { bytes, media_type });
        }
        if images.is_empty() {
            return Err(ProviderError::ResponseMapping(
                "provider returned no images".to_string(),
            ));
        }
        if images.len() != usize::from(expected_count) {
            return Err(ProviderError::ResponseMapping(format!(
                "provider returned {} images for requested count {expected_count}",
                images.len()
            )));
        }
        Ok(images)
    }
}

// Nothing past the requested count is decoded or downloaded, and all of one response's images
// together stay within the operation's response budget, however many parts or links it lists.
struct ImageBudget {
    expected: usize,
    remaining: usize,
}

impl ImageBudget {
    fn new(expected: u8, limit: usize) -> Self {
        Self {
            expected: usize::from(expected),
            remaining: limit,
        }
    }

    fn admit(&self, decoded: usize) -> Result<(), ProviderError> {
        if decoded >= self.expected {
            return Err(ProviderError::ResponseMapping(format!(
                "provider returned more than the {} requested images",
                self.expected
            )));
        }
        if self.remaining == 0 {
            return Err(ProviderError::ResponseTooLarge);
        }
        Ok(())
    }

    fn admit_encoded(&self, encoded: &str) -> Result<(), ProviderError> {
        let padding = encoded
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'=')
            .count()
            .min(2);
        let bytes = base64::decoded_len_estimate(encoded.len()).saturating_sub(padding);
        if bytes > self.remaining {
            return Err(ProviderError::ResponseTooLarge);
        }
        Ok(())
    }

    fn charge(&mut self, bytes: usize) -> Result<(), ProviderError> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(ProviderError::ResponseTooLarge)?;
        Ok(())
    }
}

fn gateway_error_type(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    value.pointer("/error/type")?.as_str().map(str::to_owned)
}

fn dispatch_error(error: ProviderError, authorized: bool) -> ProviderError {
    if !authorized {
        return error;
    }
    // Transport errors may include the URL. The caller must not replay a request whose
    // acceptance by the provider is unknown, even when no response bytes arrived.
    let safe = match error {
        ProviderError::Transport(_) => {
            ProviderError::Transport("authorized transport failed".into())
        }
        error => error,
    };
    ProviderError::NonReplayable(Box::new(safe))
}

#[async_trait]
impl ModelProvider for DeclarativeProvider {
    fn has_live_listing(&self) -> bool {
        self.manifest.operations.list_models.is_some()
    }

    fn static_models(&self) -> Vec<ProviderModel> {
        self.manifest
            .models
            .iter()
            .map(provider_model_from_manifest)
            .collect()
    }

    async fn list_models(&self) -> Result<Vec<ProviderModel>, ProviderError> {
        if let Some(operation) = self.manifest.operations.list_models.as_ref() {
            let (_, bytes) = self
                .send_buffered(&operation.request, &Value::Null, &Value::Null)
                .await?;
            decode_models(
                &self.descriptor.capabilities,
                &self.manifest.models,
                &self.manifest.mappings,
                operation,
                &bytes,
            )
        } else {
            Ok(self.static_models())
        }
    }
}

fn validate_credentials(
    manifest: &ProviderManifestV1,
    runtime: &ProviderRuntimeConfig,
) -> Result<(), ProviderError> {
    for credential in &manifest.credentials {
        if credential.required
            && runtime
                .credentials
                .get(&credential.id)
                .is_none_or(|value| value.is_empty())
        {
            return Err(ProviderError::MissingCredential(credential.id.clone()));
        }
        if credential.credential_type == CredentialType::Secret
            && runtime.configuration.get(&credential.id).is_some()
        {
            return Err(ProviderError::Configuration(format!(
                "secret credential {} must not be stored in provider configuration",
                credential.id
            )));
        }
    }
    // Credentials only ever leave the process inside a header, and a value carrying a line break
    // would be a header-injection vector. Reject it here, naming the slot, so an operator who
    // pasted a wrapped key gets a diagnosable error instead of a per-request header failure.
    for (slot, value) in &runtime.credentials {
        if HeaderValue::from_str(value).is_err() {
            return Err(ProviderError::Configuration(format!(
                "credential {slot} contains characters that cannot be sent in an HTTP header, such as a line break"
            )));
        }
    }
    Ok(())
}

fn validate_chat_request(
    request: &ChatRequest,
    capabilities: &crate::ChatCapabilities,
) -> Result<(), ProviderError> {
    if request.messages.is_empty() {
        return Err(ProviderError::Configuration(
            "chat request must contain at least one message".to_string(),
        ));
    }
    if request.max_tokens == Some(0) {
        return Err(ProviderError::Configuration(
            "chat maxTokens must be greater than zero".to_string(),
        ));
    }
    if request
        .temperature
        .is_some_and(|temperature| !temperature.is_finite())
    {
        return Err(ProviderError::Configuration(
            "chat temperature must be finite".to_string(),
        ));
    }
    if (!request.tools.is_empty() || request.tool_choice.is_some()) && !capabilities.tools {
        return Err(ProviderError::UnsupportedCapability("tools"));
    }
    let mut names = BTreeSet::new();
    for tool in &request.tools {
        if tool.name.trim().is_empty() || !names.insert(tool.name.as_str()) {
            return Err(ProviderError::Configuration(
                "chat tools must have non-empty unique names".to_string(),
            ));
        }
    }
    match request.tool_choice.as_ref() {
        Some(crate::ToolChoice::Required) if request.tools.is_empty() => {
            return Err(ProviderError::Configuration(
                "required tool choice needs at least one tool".to_string(),
            ));
        }
        Some(crate::ToolChoice::Named(name))
            if !request.tools.iter().any(|tool| tool.name == *name) =>
        {
            return Err(ProviderError::Configuration(format!(
                "named tool choice references unknown tool {name}"
            )));
        }
        _ => {}
    }
    let has_images = request.messages.iter().any(|message| {
        message.content.iter().any(|part| {
            matches!(
                part,
                ContentPart::ImageUrl { .. } | ContentPart::ImageBase64 { .. }
            )
        })
    });
    if has_images && !capabilities.vision {
        return Err(ProviderError::UnsupportedCapability("vision"));
    }
    Ok(())
}

fn validate_model_chat_request(
    request: &ChatRequest,
    model: Option<&crate::ManifestModel>,
) -> Result<(), ProviderError> {
    let Some(model) = model else {
        return Ok(());
    };
    let capabilities = model
        .capabilities
        .chat
        .as_ref()
        .ok_or(ProviderError::UnsupportedCapability("chat"))?;
    if (!request.tools.is_empty() || request.tool_choice.is_some()) && !capabilities.tools {
        return Err(ProviderError::UnsupportedCapability("tools"));
    }
    let has_images = request.messages.iter().any(|message| {
        message.content.iter().any(|part| {
            matches!(
                part,
                ContentPart::ImageUrl { .. } | ContentPart::ImageBase64 { .. }
            )
        })
    });
    if has_images && !capabilities.vision {
        return Err(ProviderError::UnsupportedCapability("vision"));
    }
    // Absent metadata means unknown, not unsupported: providers that discover their models
    // live return catalog-free entries, so only an explicit false rejects the request.
    if request.web_search
        && !model
            .metadata
            .get("supportsWebSearch")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    {
        return Err(ProviderError::UnsupportedCapability("web_search"));
    }
    Ok(())
}

fn validate_configuration(
    manifest: &ProviderManifestV1,
    configuration: &Value,
) -> Result<(), ProviderError> {
    let encoded_size = serde_json::to_vec(configuration)
        .map_err(|error| ProviderError::Configuration(error.to_string()))?
        .len();
    if encoded_size > MAX_CONFIGURATION_BYTES {
        return Err(ProviderError::Configuration(format!(
            "provider configuration exceeds the {MAX_CONFIGURATION_BYTES}-byte limit"
        )));
    }
    let Some(schema) = manifest.configuration_schema.as_ref() else {
        return Ok(());
    };
    let validator = jsonschema::validator_for(schema).map_err(|error| {
        ProviderError::InvalidManifest(format!("configurationSchema is invalid: {error}"))
    })?;
    validator.validate(configuration).map_err(|error| {
        ProviderError::Configuration(format!("configuration does not match schema: {error}"))
    })
}

fn manifest_capabilities(capabilities: &ManifestCapabilities) -> ProviderCapabilities {
    ProviderCapabilities {
        chat: capabilities
            .chat
            .as_ref()
            .map(|chat| crate::ChatCapabilities {
                streaming: chat.streaming,
                tools: chat.tools,
                vision: chat.vision,
                reasoning: chat.reasoning,
            }),
        embeddings: capabilities.embeddings,
        image_generation: capabilities.image_generation,
        model_listing: capabilities.model_listing,
    }
}

/// Confirms a joined operation URL is still inside the configured base URL.
///
/// The path prefix is checked on the *normalised* URL rather than on the manifest template, because
/// the URL standard resolves percent-encoded dot segments (`%2e%2e`) as well as literal ones, and a
/// templated value such as a caller-supplied model id can contain either.
/// Clamps a manifest-declared timeout to the operator's ceiling, never below 1ms.
fn clamp_timeout(declared: Option<u64>, ceiling: u64) -> u64 {
    declared.unwrap_or(ceiling).min(ceiling).max(1)
}

fn ensure_within_base(base: &Url, operation: &Url) -> Result<(), ProviderError> {
    if base.scheme() != operation.scheme()
        || base.host_str() != operation.host_str()
        || base.port_or_known_default() != operation.port_or_known_default()
        || !operation.path().starts_with(base.path())
    {
        return Err(ProviderError::UrlNotAllowed(
            "operation path escaped the provider base URL".to_string(),
        ));
    }
    Ok(())
}

fn render_template(template: &str, context: &MappingContext) -> Result<String, ProviderError> {
    let mut output = String::with_capacity(template.len());
    let mut remainder = template;
    while let Some(start) = remainder.find("${") {
        output.push_str(&remainder[..start]);
        let expression = &remainder[start + 2..];
        let end = expression.find('}').ok_or_else(|| {
            ProviderError::PayloadMapping(format!("unclosed path template in {template}"))
        })?;
        let path = &expression[..end];
        let value = resolve_path(context.root(), path).ok_or_else(|| {
            ProviderError::PayloadMapping(format!("template path does not exist: {path}"))
        })?;
        let value = scalar_to_string(value, "path template")?;
        // Dots stay unencoded, so a value that is only dots would still be a path segment.
        if value == "." || value == ".." {
            return Err(ProviderError::UrlNotAllowed(format!(
                "path template value is a dot segment: {path}"
            )));
        }
        output.push_str(&utf8_percent_encode(&value, PATH_VALUE).to_string());
        remainder = &expression[end + 1..];
    }
    output.push_str(remainder);
    Ok(output)
}

fn append_query_value(
    query: &mut Vec<(String, String)>,
    name: &str,
    value: &Value,
) -> Result<(), ProviderError> {
    match value {
        Value::Null => {}
        Value::Array(values) => {
            for value in values {
                query.push((name.to_string(), scalar_to_string(value, "query mapping")?));
            }
        }
        value => {
            query.push((name.to_string(), scalar_to_string(value, "query mapping")?));
        }
    }
    Ok(())
}

fn scalar_to_string(value: &Value, label: &str) -> Result<String, ProviderError> {
    match value {
        Value::String(value) => Ok(value.clone()),
        Value::Bool(value) => Ok(value.to_string()),
        Value::Number(value) => Ok(value.to_string()),
        _ => Err(ProviderError::PayloadMapping(format!(
            "{label} must produce a string, number, or boolean"
        ))),
    }
}

fn bounded_json(value: &impl Serialize, limit: usize) -> Result<Vec<u8>, ProviderError> {
    struct Writer {
        bytes: Vec<u8>,
        limit: usize,
    }
    impl std::io::Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
                return Err(std::io::Error::other("body limit exceeded"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = Writer {
        bytes: Vec::new(),
        limit,
    };
    serde_json::to_writer(&mut writer, value).map_err(|_| {
        ProviderError::PayloadMapping("authorized request body is too large".into())
    })?;
    Ok(writer.bytes)
}

fn apply_body(
    builder: RequestBuilder,
    encoding: BodyEncoding,
    body: Option<Value>,
) -> Result<RequestBuilder, ProviderError> {
    let Some(body) = body else {
        return Ok(builder);
    };
    match encoding {
        BodyEncoding::Json => Ok(builder.json(&body)),
        BodyEncoding::Form => {
            let object = body.as_object().ok_or_else(|| {
                ProviderError::PayloadMapping("form body must be an object".to_string())
            })?;
            let mut form = Vec::with_capacity(object.len());
            for (name, value) in object {
                form.push((name.clone(), scalar_to_string(value, "form field")?));
            }
            Ok(builder.form(&form))
        }
        BodyEncoding::Multipart => Ok(builder.multipart(build_multipart(body)?)),
        BodyEncoding::Text => Ok(builder.body(
            body.as_str()
                .ok_or_else(|| {
                    ProviderError::PayloadMapping("text body must be a string".to_string())
                })?
                .to_string(),
        )),
        BodyEncoding::Binary => {
            let encoded = body.as_str().ok_or_else(|| {
                ProviderError::PayloadMapping("binary body must be a base64 string".to_string())
            })?;
            let bytes = STANDARD.decode(encoded).map_err(|error| {
                ProviderError::PayloadMapping(format!("binary body is not valid base64: {error}"))
            })?;
            Ok(builder.body(bytes))
        }
        BodyEncoding::None => Err(ProviderError::PayloadMapping(
            "bodyEncoding none cannot be used with a mapped body".to_string(),
        )),
    }
}

fn build_multipart(body: Value) -> Result<Form, ProviderError> {
    let object = body.as_object().ok_or_else(|| {
        ProviderError::PayloadMapping("multipart body must be an object".to_string())
    })?;
    let mut form = Form::new();
    for (name, value) in object {
        if let Some(values) = value.as_array() {
            for value in values {
                form = form.part(name.clone(), multipart_part(name, value)?);
            }
        } else {
            form = form.part(name.clone(), multipart_part(name, value)?);
        }
    }
    Ok(form)
}

fn multipart_part(name: &str, value: &Value) -> Result<Part, ProviderError> {
    if let Some(value) = value.as_str() {
        return Ok(Part::text(value.to_string()));
    }
    if value.is_number() || value.is_boolean() {
        return Ok(Part::text(scalar_to_string(value, "multipart field")?));
    }
    let object = value.as_object().ok_or_else(|| {
        ProviderError::PayloadMapping(format!(
            "multipart field {name} must be a string, file object, or array of those values"
        ))
    })?;
    let encoded = object.get("data").and_then(Value::as_str).ok_or_else(|| {
        ProviderError::PayloadMapping(format!("multipart file field {name} requires base64 data"))
    })?;
    let bytes = STANDARD.decode(encoded).map_err(|error| {
        ProviderError::PayloadMapping(format!(
            "multipart field {name} is not valid base64: {error}"
        ))
    })?;
    let mut part = Part::bytes(bytes);
    if let Some(filename) = object.get("filename").and_then(Value::as_str) {
        part = part.file_name(filename.to_string());
    }
    if let Some(media_type) = object.get("mediaType").and_then(Value::as_str) {
        part = part.mime_str(media_type).map_err(|error| {
            ProviderError::PayloadMapping(format!(
                "multipart field {name} has invalid media type: {error}"
            ))
        })?;
    }
    Ok(part)
}

async fn ensure_success(response: Response) -> Result<Response, ProviderError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    // Drain a bounded prefix of the error body so the connection can be reused, but never let a
    // read failure or an oversized body replace the status callers key their backoff off.
    let _ = read_limited(response, MAX_ERROR_BODY_BYTES).await;
    if status == StatusCode::PAYMENT_REQUIRED {
        return Err(ProviderError::PaymentRequired);
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(ProviderError::QuotaExhausted);
    }
    Err(ProviderError::HttpStatus {
        status: status.as_u16(),
        message: status
            .canonical_reason()
            .unwrap_or("provider request failed")
            .to_string(),
    })
}

async fn read_limited(response: Response, limit: usize) -> Result<Vec<u8>, ProviderError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(ProviderError::ResponseTooLarge);
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(ProviderError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn decode_embeddings(
    operation: &EmbeddingOperation,
    request: &EmbeddingRequest,
    bytes: &[u8],
) -> Result<EmbeddingResult, ProviderError> {
    let root = decode_structured(operation.response.body_encoding, bytes)?;
    let items = select(&root, &operation.response.items_pointer)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::ResponseMapping("embedding items pointer is not an array".to_string())
        })?;
    let mut indexed = Vec::with_capacity(items.len());
    for (position, item) in items.iter().enumerate() {
        let vector = select(item, &operation.response.vector_pointer)
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ProviderError::ResponseMapping(format!(
                    "embedding item {position} does not contain a vector"
                ))
            })?
            .iter()
            .map(|value| {
                let value = value.as_f64().ok_or_else(|| {
                    ProviderError::ResponseMapping("embedding value is not numeric".to_string())
                })?;
                if !value.is_finite() {
                    return Err(ProviderError::ResponseMapping(
                        "embedding value must be finite".to_string(),
                    ));
                }
                let value = value as f32;
                if !value.is_finite() {
                    return Err(ProviderError::ResponseMapping(
                        "embedding value is outside the supported f32 range".to_string(),
                    ));
                }
                Ok(value)
            })
            .collect::<Result<Vec<_>, ProviderError>>()?;
        if vector.is_empty() {
            return Err(ProviderError::ResponseMapping(
                "embedding vectors must not be empty".to_string(),
            ));
        }
        let index = match operation.response.index_pointer.as_deref() {
            Some(pointer) => select(item, pointer)
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| {
                    ProviderError::ResponseMapping(format!(
                        "embedding item {position} has a missing or invalid index"
                    ))
                })?,
            None => position,
        };
        indexed.push((index, vector));
    }
    if indexed.len() != request.inputs.len() {
        return Err(ProviderError::ResponseMapping(format!(
            "provider returned {} embedding vectors for {} inputs",
            indexed.len(),
            request.inputs.len()
        )));
    }
    indexed.sort_by_key(|(index, _)| *index);
    for (expected, (actual, _)) in indexed.iter().enumerate() {
        if *actual != expected {
            return Err(ProviderError::ResponseMapping(format!(
                "embedding indices must contain each value from 0 to {}; found {actual} at position {expected}",
                request.inputs.len().saturating_sub(1)
            )));
        }
    }
    let expected_dimensions = request
        .dimensions
        .map(|value| value as usize)
        .or_else(|| indexed.first().map(|(_, vector)| vector.len()))
        .unwrap_or_default();
    if indexed
        .iter()
        .any(|(_, vector)| vector.len() != expected_dimensions)
    {
        return Err(ProviderError::ResponseMapping(format!(
            "embedding vectors must all contain {expected_dimensions} dimensions"
        )));
    }
    Ok(EmbeddingResult {
        vectors: indexed.into_iter().map(|(_, vector)| vector).collect(),
        usage: operation
            .response
            .usage
            .as_ref()
            .map(|usage| map_usage(&root, usage))
            .transpose()?,
    })
}

fn validate_image_media_type(media_type: &str) -> Result<(), ProviderError> {
    let normalized = media_type.to_ascii_lowercase();
    if !matches!(
        normalized.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        return Err(ProviderError::ResponseMapping(format!(
            "provider returned unsupported image media type {media_type}"
        )));
    }
    Ok(())
}

fn decode_models(
    provider_capabilities: &ProviderCapabilities,
    catalog: &[ManifestModel],
    mappings: &BTreeMap<String, crate::MappingExpression>,
    operation: &ModelListOperation,
    bytes: &[u8],
) -> Result<Vec<ProviderModel>, ProviderError> {
    let root = decode_structured(operation.response.body_encoding, bytes)?;
    let items = select(&root, &operation.response.models_pointer)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ProviderError::ResponseMapping("model list pointer is not an array".to_string())
        })?;
    let catalog = catalog
        .iter()
        .map(|model| (model.id.as_str(), model))
        .collect::<BTreeMap<_, _>>();
    let mut seen = BTreeSet::new();
    let mut models = Vec::with_capacity(items.len());
    for item in items {
        let mut model = if let Some(mapping) = &operation.response.model_mapping {
            let value = evaluate_mapping(
                mapping,
                &MappingContext::new(json!({"item": item})),
                mappings,
            )?;
            let mapped: ManifestModel = serde_json::from_value(value).map_err(|error| {
                ProviderError::ResponseMapping(format!(
                    "modelMapping did not produce a canonical model: {error}"
                ))
            })?;
            validate_dynamic_model(&mapped)?;
            provider_model_from_manifest(&mapped)
        } else {
            let id_pointer = operation.response.id_pointer.as_deref().ok_or_else(|| {
                ProviderError::ResponseMapping(
                    "pointer-based model listing has no idPointer".to_string(),
                )
            })?;
            let id = select(item, id_pointer)
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ProviderError::ResponseMapping("model id is not a string".to_string())
                })?;
            let name = operation
                .response
                .name_pointer
                .as_deref()
                .and_then(|pointer| select(item, pointer))
                .and_then(Value::as_str)
                .unwrap_or(id);
            if id.trim().is_empty() || name.trim().is_empty() {
                return Err(ProviderError::ResponseMapping(
                    "provider returned an empty model id or name".to_string(),
                ));
            }
            let model_type = operation.response.default_model_type.ok_or_else(|| {
                ProviderError::ResponseMapping(
                    "pointer-based model listing has no defaultModelType".to_string(),
                )
            })?;
            let capabilities = operation
                .response
                .default_capabilities
                .as_ref()
                .ok_or_else(|| {
                    ProviderError::ResponseMapping(
                        "pointer-based model listing has no defaultCapabilities".to_string(),
                    )
                })?;
            ProviderModel {
                id: ModelId::new(id),
                name: name.to_string(),
                model_type,
                capabilities: manifest_capabilities(capabilities),
                metadata: item.clone(),
            }
        };
        if let Some(enrichment) = catalog.get(model.id.as_str()) {
            model.name = enrichment.name.clone();
            model.model_type = enrichment.model_type;
            model.capabilities = manifest_capabilities(&enrichment.capabilities);
            model.metadata = merge_model_metadata(model.metadata, enrichment.metadata.clone());
        }
        if !model_capabilities_are_subset(&model.capabilities, provider_capabilities) {
            return Err(ProviderError::ResponseMapping(format!(
                "model {} declares a capability the provider does not support",
                model.id
            )));
        }
        if !seen.insert(model.id.to_string()) {
            return Err(ProviderError::ResponseMapping(format!(
                "provider returned duplicate model id {}",
                model.id
            )));
        }
        models.push(model);
    }
    Ok(models)
}

fn model_capabilities_are_subset(
    model: &ProviderCapabilities,
    provider: &ProviderCapabilities,
) -> bool {
    let chat_supported = match (&model.chat, &provider.chat) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(model), Some(provider)) => {
            (!model.streaming || provider.streaming)
                && (!model.tools || provider.tools)
                && (!model.vision || provider.vision)
                && (!model.reasoning || provider.reasoning)
        }
    };
    chat_supported
        && (!model.embeddings || provider.embeddings)
        && (!model.image_generation || provider.image_generation)
}

fn validate_dynamic_model(model: &ManifestModel) -> Result<(), ProviderError> {
    if model.id.trim().is_empty() || model.name.trim().is_empty() {
        return Err(ProviderError::ResponseMapping(
            "modelMapping produced an empty model id or name".to_string(),
        ));
    }
    if !model.metadata.is_null() && !model.metadata.is_object() {
        return Err(ProviderError::ResponseMapping(format!(
            "modelMapping metadata for {} must be an object",
            model.id
        )));
    }
    let matches_type = match model.model_type {
        crate::ProviderModelType::TextGenerator => {
            model.capabilities.chat.is_some()
                && !model.capabilities.embeddings
                && !model.capabilities.image_generation
        }
        crate::ProviderModelType::TextEmbedder => {
            model.capabilities.chat.is_none()
                && model.capabilities.embeddings
                && !model.capabilities.image_generation
        }
        crate::ProviderModelType::ImageGenerator => {
            model.capabilities.chat.is_none()
                && !model.capabilities.embeddings
                && model.capabilities.image_generation
        }
    };
    if !matches_type || model.capabilities.model_listing {
        return Err(ProviderError::ResponseMapping(format!(
            "modelMapping capabilities for {} do not match modelType",
            model.id
        )));
    }
    Ok(())
}

fn provider_model_from_manifest(model: &ManifestModel) -> ProviderModel {
    ProviderModel {
        id: ModelId::new(model.id.clone()),
        name: model.name.clone(),
        model_type: model.model_type,
        capabilities: manifest_capabilities(&model.capabilities),
        metadata: model.metadata.clone(),
    }
}

fn merge_model_metadata(dynamic: Value, catalog: Value) -> Value {
    let Value::Object(catalog) = catalog else {
        return dynamic;
    };
    let mut merged = dynamic.as_object().cloned().unwrap_or_default();
    merged.extend(catalog);
    Value::Object(merged)
}

/// TODO: `StructuredBodyEncoding::TextJson` is accepted by the manifest schema but is decoded
/// exactly like `Json` today, because `serde_json` already ignores the declared content type. Give
/// the variant distinct behaviour or drop it from the schema before manifests start relying on it.
fn decode_structured(
    _encoding: StructuredBodyEncoding,
    bytes: &[u8],
) -> Result<Value, ProviderError> {
    serde_json::from_slice(bytes).map_err(ProviderError::from)
}

fn select<'a>(root: &'a Value, pointer: &str) -> Option<&'a Value> {
    if pointer.is_empty() {
        Some(root)
    } else {
        root.pointer(pointer)
    }
}

fn select_array<'a>(
    root: &'a Value,
    pointer: Option<&str>,
    label: &str,
) -> Result<&'a Vec<Value>, ProviderError> {
    let selected = pointer
        .and_then(|pointer| select(root, pointer))
        .unwrap_or(root);
    selected
        .as_array()
        .ok_or_else(|| ProviderError::ResponseMapping(format!("{label} pointer is not an array")))
}

fn map_usage(root: &Value, mapping: &UsageMapping) -> Result<TokenUsage, ProviderError> {
    let output_tokens = crate::sse::with_added_tokens(
        mapped_u32(root, mapping.output_tokens.as_deref()),
        mapped_u32(root, mapping.reasoning_output_tokens.as_deref()),
    )?;
    let text_output_tokens = mapped_u32(root, mapping.text_output_tokens.as_deref());
    let image_output_tokens = match mapping.image_output_tokens.as_deref() {
        // Like the gateway: an OpenAI-style image response without the split generated only
        // image tokens, but Gemini output with no IMAGE entry is text.
        Some(pointer) => mapped_u32(root, Some(pointer))
            .or_else(|| output_tokens?.checked_sub(text_output_tokens.unwrap_or(0))),
        None => image_modality_tokens(root, &mapping.image_output_details),
    };
    crate::sse::normalize_token_usage(
        TokenUsage {
            input_tokens: crate::sse::with_added_tokens(
                mapped_u32(root, mapping.input_tokens.as_deref()),
                mapped_u32(root, mapping.tool_use_input_tokens.as_deref()),
            )?,
            text_input_tokens: mapped_u32(root, mapping.text_input_tokens.as_deref()),
            image_input_tokens: mapped_u32(root, mapping.image_input_tokens.as_deref())
                .or_else(|| image_modality_tokens(root, &mapping.image_input_details)),
            output_tokens,
            total_tokens: mapped_u32(root, mapping.total_tokens.as_deref()),
            cached_input_tokens: mapped_u32(root, mapping.cached_input_tokens.as_deref()),
            cache_creation_tokens: mapped_u32(root, mapping.cache_creation_tokens.as_deref()),
            cached_image_input_tokens: mapped_u32(
                root,
                mapping.cached_image_input_tokens.as_deref(),
            )
            .or_else(|| image_modality_tokens(root, &mapping.cached_image_input_details)),
            text_output_tokens,
            image_output_tokens,
        },
        mapping.input_tokens_include_cached,
        mapping.input_tokens_include_cache_creation,
    )
}

// Like the gateway: a details array counts only if all its IMAGE entries carry a token count.
fn image_modality_tokens(root: &Value, pointers: &[String]) -> Option<u32> {
    let per_array = pointers.iter().map(|pointer| {
        let images = select(root, pointer)?
            .as_array()?
            .iter()
            .filter(|entry| entry.get("modality").and_then(Value::as_str) == Some("IMAGE"))
            .map(|entry| entry.get("tokenCount").and_then(crate::sse::value_to_u32))
            .collect::<Option<Vec<_>>>()?;
        (!images.is_empty()).then(|| images.into_iter().try_fold(0u32, u32::checked_add))?
    });
    per_array
        .flatten()
        .try_fold(None, |total: Option<u32>, tokens| {
            total.unwrap_or(0).checked_add(tokens).map(Some)
        })
        .flatten()
}

fn mapped_u32(root: &Value, pointer: Option<&str>) -> Option<u32> {
    pointer
        .and_then(|pointer| select(root, pointer))
        .and_then(crate::sse::value_to_u32)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    #[test]
    fn gemini_image_tokens_come_from_the_modality_details() {
        let mapping: crate::manifest::UsageMapping = serde_json::from_value(json!({
            "inputTokens": "/usageMetadata/promptTokenCount",
            "toolUseInputTokens": "/usageMetadata/toolUsePromptTokenCount",
            "outputTokens": "/usageMetadata/candidatesTokenCount",
            "reasoningOutputTokens": "/usageMetadata/thoughtsTokenCount",
            "cachedInputTokens": "/usageMetadata/cachedContentTokenCount",
            "imageInputDetails": ["/usageMetadata/promptTokensDetails", "/usageMetadata/toolUsePromptTokensDetails"],
            "cachedImageInputDetails": ["/usageMetadata/cacheTokensDetails"],
            "imageOutputDetails": ["/usageMetadata/candidatesTokensDetails"]
        }))
        .unwrap();
        let usage = |metadata: Value| {
            super::map_usage(&json!({ "usageMetadata": metadata }), &mapping).unwrap()
        };
        let edit = usage(json!({
            "promptTokenCount": 1400, "candidatesTokenCount": 1290, "thoughtsTokenCount": 400,
            "promptTokensDetails": [{"modality": "TEXT", "tokenCount": 120}, {"modality": "IMAGE", "tokenCount": 1280}],
            "candidatesTokensDetails": [{"modality": "IMAGE", "tokenCount": 1120}, {"modality": "TEXT", "tokenCount": 170}]
        }));
        assert_eq!(edit.image_input_tokens, Some(1280));
        assert_eq!(edit.image_output_tokens, Some(1120));
        assert_eq!(
            edit.output_tokens,
            Some(1690),
            "thoughts and text stay at the text rate"
        );
        assert_eq!(edit.cached_image_input_tokens, None);

        let grounded = usage(json!({
            "promptTokenCount": 100, "toolUsePromptTokenCount": 50, "candidatesTokenCount": 10,
            "toolUsePromptTokensDetails": [{"modality": "IMAGE", "tokenCount": 30}],
            "candidatesTokensDetails": [{"modality": "TEXT", "tokenCount": 10}]
        }));
        assert_eq!(grounded.image_input_tokens, Some(30));
        assert_eq!(grounded.image_output_tokens, None, "no IMAGE entry");
        let text_only = usage(json!({"promptTokenCount": 10, "candidatesTokenCount": 40}));
        assert_eq!(
            text_only.image_output_tokens, None,
            "no details: billed as text, not as image output"
        );

        let malformed = usage(json!({
            "promptTokenCount": 10, "candidatesTokenCount": 10,
            "candidatesTokensDetails": [{"modality": "IMAGE"}]
        }));
        assert_eq!(
            malformed.image_output_tokens, None,
            "an IMAGE entry without a count"
        );
    }

    #[test]
    fn gemini_tool_use_prompt_tokens_are_billed_as_input() {
        let mapping: crate::manifest::UsageMapping = serde_json::from_value(json!({
            "inputTokens": "/usageMetadata/promptTokenCount",
            "toolUseInputTokens": "/usageMetadata/toolUsePromptTokenCount",
            "outputTokens": "/usageMetadata/candidatesTokenCount",
            "reasoningOutputTokens": "/usageMetadata/thoughtsTokenCount"
        }))
        .unwrap();
        let usage = |metadata: Value| {
            super::map_usage(&json!({ "usageMetadata": metadata }), &mapping).unwrap()
        };
        let grounded = usage(
            json!({"promptTokenCount": 190000, "toolUsePromptTokenCount": 15000,
            "candidatesTokenCount": 2000, "thoughtsTokenCount": 1000}),
        );
        assert_eq!(
            grounded.input_tokens,
            Some(205_000),
            "the tier is chosen on 205K, like the wallet"
        );
        assert_eq!(grounded.output_tokens, Some(3_000));
        let plain = usage(json!({"promptTokenCount": 1000, "candidatesTokenCount": 500}));
        assert_eq!(plain.input_tokens, Some(1_000));
    }

    #[test]
    fn image_usage_maps_cached_image_and_output_details() {
        let mapping: crate::manifest::UsageMapping = serde_json::from_value(json!({
            "inputTokens": "/usage/input_tokens",
            "imageInputTokens": "/usage/input_tokens_details/image_tokens",
            "cachedInputTokens": "/usage/input_tokens_details/cached_tokens",
            "cachedImageInputTokens": "/usage/input_tokens_details/cached_tokens_details/image_tokens",
            "outputTokens": "/usage/output_tokens",
            "textOutputTokens": "/usage/output_tokens_details/text_tokens",
            "imageOutputTokens": "/usage/output_tokens_details/image_tokens"
        }))
        .unwrap();
        let usage = super::map_usage(
            &json!({"usage": {
                "input_tokens": 1200,
                "input_tokens_details": {"image_tokens": 1000, "cached_tokens": 700,
                    "cached_tokens_details": {"image_tokens": 500}},
                "output_tokens": 100,
                "output_tokens_details": {"text_tokens": 10, "image_tokens": 90}
            }}),
            &mapping,
        )
        .unwrap();
        assert_eq!(usage.input_tokens, Some(1200));
        assert_eq!(usage.image_input_tokens, Some(1000));
        assert_eq!(usage.cached_input_tokens, Some(700));
        assert_eq!(usage.cached_image_input_tokens, Some(500));
        assert_eq!(usage.output_tokens, Some(100));
        assert_eq!(usage.text_output_tokens, Some(10));
        assert_eq!(usage.image_output_tokens, Some(90));

        let older = super::map_usage(
            &json!({"usage": {"input_tokens": 12, "output_tokens": 100}}),
            &mapping,
        )
        .unwrap();
        assert_eq!(older.cached_image_input_tokens, None);
        assert_eq!(
            older.image_output_tokens,
            Some(100),
            "without the split every output token is an image token"
        );
        let text_split = super::map_usage(
            &json!({"usage": {"input_tokens": 12, "output_tokens": 100,
                "output_tokens_details": {"text_tokens": 10}}}),
            &mapping,
        )
        .unwrap();
        assert_eq!(text_split.image_output_tokens, Some(90));
    }

    #[test]
    fn image_responses_stop_at_the_requested_count_and_share_one_byte_budget() {
        let mut budget = super::ImageBudget::new(2, 10);
        assert!(budget.admit(0).is_ok());
        assert!(budget.charge(6).is_ok());
        assert!(budget.admit(1).is_ok());
        assert_eq!(budget.remaining, 4);
        assert!(matches!(
            budget.charge(5),
            Err(crate::ProviderError::ResponseTooLarge)
        ));
        assert!(budget.admit(2).is_err());
    }

    #[test]
    fn inline_images_check_remaining_bytes_before_decoding_without_rejecting_padding() {
        let mut budget = super::ImageBudget::new(2, 1);
        assert!(budget.admit_encoded("YQ==").is_ok());
        assert!(matches!(
            budget.admit_encoded("YWI="),
            Err(crate::ProviderError::ResponseTooLarge)
        ));
        budget.charge(1).unwrap();
        assert!(matches!(
            budget.admit(1),
            Err(crate::ProviderError::ResponseTooLarge)
        ));
    }

    #[test]
    fn authorized_body_limit_counts_escaped_wire_bytes_exactly() {
        let value = json!({"text":"\n\"é"});
        let expected = serde_json::to_vec(&value).unwrap();
        assert_eq!(
            super::bounded_json(&value, expected.len()).unwrap(),
            expected
        );
        assert!(super::bounded_json(&value, expected.len() - 1).is_err());
        assert!(super::bounded_json(&"x".repeat(1024), 128).is_err());
    }

    use crate::{
        ChatCapabilities, ChatMessage, ChatRequest, ChatRole, ContentPart, EmbeddingOperation,
        EmbeddingRequest, ModelId, ProviderEvent, ToolCallId, ToolChoice, ToolDefinition,
        mapping::MappingContext,
    };

    use url::Url;

    use super::{
        DeclarativeProvider, ObservedToolCalls, ProviderRuntimeConfig, decode_embeddings,
        ensure_within_base, render_template, validate_chat_request, validate_image_media_type,
        validate_model_chat_request, validate_tool_results,
    };

    fn embedding_operation() -> EmbeddingOperation {
        serde_json::from_value(json!({
            "method": "POST",
            "path": "embeddings",
            "bodyEncoding": "json",
            "body": {},
            "response": {
                "itemsPointer": "/data",
                "vectorPointer": "/embedding",
                "indexPointer": "/index"
            }
        }))
        .unwrap()
    }

    fn embedding_request(inputs: usize, dimensions: Option<u32>) -> EmbeddingRequest {
        EmbeddingRequest {
            model: ModelId::new("embed"),
            inputs: (0..inputs).map(|index| index.to_string()).collect(),
            dimensions,
            options: Value::Null,
        }
    }

    #[test]
    fn rejects_missing_duplicate_and_inconsistent_embeddings() {
        let operation = embedding_operation();
        let missing = serde_json::to_vec(&json!({
            "data": [{"index": 0, "embedding": [1.0, 2.0]}]
        }))
        .unwrap();
        assert!(decode_embeddings(&operation, &embedding_request(2, None), &missing).is_err());

        let duplicate = serde_json::to_vec(&json!({
            "data": [
                {"index": 0, "embedding": [1.0, 2.0]},
                {"index": 0, "embedding": [3.0, 4.0]}
            ]
        }))
        .unwrap();
        assert!(decode_embeddings(&operation, &embedding_request(2, None), &duplicate).is_err());

        let dimensions = serde_json::to_vec(&json!({
            "data": [
                {"index": 0, "embedding": [1.0, 2.0]},
                {"index": 1, "embedding": [3.0]}
            ]
        }))
        .unwrap();
        assert!(
            decode_embeddings(&operation, &embedding_request(2, Some(2)), &dimensions).is_err()
        );

        for malformed_index in [json!(null), json!("0"), json!(-1)] {
            let body = serde_json::to_vec(&json!({
                "data": [{"index": malformed_index, "embedding": [1.0, 2.0]}]
            }))
            .unwrap();
            assert!(
                decode_embeddings(&operation, &embedding_request(1, None), &body).is_err(),
                "declared index pointer accepted {malformed_index}"
            );
        }
    }

    #[test]
    fn rejects_malformed_tool_call_lifecycle() {
        let mut observed = ObservedToolCalls::default();
        let id = ToolCallId::new("call-1");
        assert!(
            observed
                .record(&ProviderEvent::ToolArgumentsDelta {
                    id: id.clone(),
                    fragment: "{}".to_string(),
                })
                .is_err()
        );
        observed
            .record(&ProviderEvent::ToolCallStart {
                id: id.clone(),
                name: "lookup".to_string(),
                index: 0,
            })
            .unwrap();
        assert!(
            observed
                .record(&ProviderEvent::ToolCallStart {
                    id: id.clone(),
                    name: "lookup".to_string(),
                    index: 0,
                })
                .is_err()
        );
        assert!(observed.take_calls().is_err());
    }

    #[test]
    fn path_templates_encode_each_dynamic_value() {
        let context = MappingContext::new(json!({"request": {"model": "team/model one"}}));
        assert_eq!(
            render_template("chat/${request.model}", &context).unwrap(),
            "chat/team%2Fmodel%20one"
        );
    }

    #[test]
    fn path_templates_keep_unreserved_characters_intact() {
        let context = MappingContext::new(json!({"request": {"model": "gpt-4.1-mini_v2~beta"}}));
        // Encoding the unreserved set would send `gpt%2D4%2E1%2Dmini`, which providers 404 on.
        assert_eq!(
            render_template("models/${request.model}:stream", &context).unwrap(),
            "models/gpt-4.1-mini_v2~beta:stream"
        );
    }

    #[test]
    fn path_templates_refuse_a_value_that_is_a_dot_segment() {
        for model in [".", ".."] {
            let context = MappingContext::new(json!({"request": {"model": model}}));
            assert!(matches!(
                render_template("models/${request.model}/chat", &context),
                Err(crate::ProviderError::UrlNotAllowed(_))
            ));
        }
        let context = MappingContext::new(json!({"request": {"model": "..v2"}}));
        assert_eq!(
            render_template("models/${request.model}", &context).unwrap(),
            "models/..v2"
        );
    }

    #[test]
    fn rejects_operation_urls_that_climb_out_of_the_base_path() {
        let base = Url::parse("https://api.example.com/v1/").unwrap();
        for path in ["chat", "chat/completions", ""] {
            let joined = base.join(path).unwrap();
            ensure_within_base(&base, &joined).unwrap();
        }
        // The URL standard resolves `%2e%2e` as a parent segment just like `..`, so both spellings
        // have to be caught after normalisation rather than in the manifest template alone.
        for path in [
            "../admin",
            "%2e%2e/admin",
            "%2E%2E/%2e%2e/admin",
            ".%2e/admin",
        ] {
            let joined = base.join(path).unwrap();
            assert!(
                ensure_within_base(&base, &joined).is_err(),
                "{path} joined to {joined} should be rejected"
            );
        }
        assert!(
            ensure_within_base(
                &base,
                &Url::parse("https://evil.example.com/v1/chat").unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_embedding_vectors_that_are_not_finite_numbers() {
        let operation = embedding_operation();
        for vector in [json!(["1.0"]), json!([[1.0]]), json!([1e40]), json!([])] {
            let body =
                serde_json::to_vec(&json!({"data": [{"index": 0, "embedding": vector}]})).unwrap();
            assert!(
                decode_embeddings(&operation, &embedding_request(1, None), &body).is_err(),
                "{vector} should not decode"
            );
        }
        // f64 values outside the f32 range collapse to infinity and must not reach the caller.
        let body =
            serde_json::to_vec(&json!({"data": [{"index": 0, "embedding": [1.5, -2.5]}]})).unwrap();
        assert_eq!(
            decode_embeddings(&operation, &embedding_request(1, None), &body)
                .unwrap()
                .vectors,
            vec![vec![1.5_f32, -2.5_f32]]
        );
    }

    #[test]
    fn rejects_embedding_indices_outside_the_requested_range() {
        let operation = embedding_operation();
        let body = serde_json::to_vec(&json!({
            "data": [
                {"index": 0, "embedding": [1.0]},
                {"index": 7, "embedding": [2.0]}
            ]
        }))
        .unwrap();
        assert!(decode_embeddings(&operation, &embedding_request(2, None), &body).is_err());
    }

    #[test]
    fn rejects_embedding_dimensions_that_disagree_with_the_request() {
        let operation = embedding_operation();
        let body =
            serde_json::to_vec(&json!({"data": [{"index": 0, "embedding": [1.0, 2.0]}]})).unwrap();
        assert!(decode_embeddings(&operation, &embedding_request(1, Some(3)), &body).is_err());
        assert!(decode_embeddings(&operation, &embedding_request(1, Some(2)), &body).is_ok());
    }

    #[test]
    fn rejects_credentials_that_cannot_be_sent_as_a_header() {
        let manifest = crate::ProviderManifestV1::from_json(
            &serde_json::to_vec(&json!({
                "manifestVersion": "1.0",
                "id": "keyed",
                "version": "1.0",
                "name": "Keyed",
                "baseUrl": "https://api.example.com/v1/",
                "credentials": [{"id": "api_key", "type": "secret", "required": true}],
                "capabilities": {},
                "operations": {}
            }))
            .unwrap(),
        )
        .unwrap();
        let with_key = |key: &str| {
            DeclarativeProvider::new(
                manifest.clone(),
                ProviderRuntimeConfig {
                    credentials: std::collections::BTreeMap::from([(
                        "api_key".to_string(),
                        key.to_string(),
                    )]),
                    ..Default::default()
                },
            )
        };
        assert!(with_key("sk-proj-abc123").is_ok());
        // A key pasted with line wrapping is a header-injection vector, and the failure has to name
        // the slot instead of surfacing as an opaque per-request header error.
        let error = match with_key("sk-proj-abc\n123") {
            Ok(_) => panic!("a line-wrapped credential must be rejected"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("api_key"), "{error}");
        assert!(!error.contains("sk-proj"), "credential leaked: {error}");
        assert!(with_key("sk-proj-abc\r\nHost: evil").is_err());
    }

    #[test]
    fn only_accepts_image_media_types() {
        for media_type in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            assert!(
                validate_image_media_type(media_type).is_ok(),
                "{media_type}"
            );
        }
        for media_type in ["text/html", "image/svg+xml", "image/x-icon"] {
            assert!(
                validate_image_media_type(media_type).is_err(),
                "{media_type}"
            );
        }
    }

    #[test]
    fn rejects_unsupported_or_incoherent_chat_features_before_http() {
        let text = ChatMessage {
            role: ChatRole::User,
            content: vec![ContentPart::Text {
                text: "hello".to_string(),
            }],
            tool_calls: Vec::new(),
            tool_result: None,
        };
        let mut request = ChatRequest {
            model: ModelId::new("chat"),
            messages: vec![text.clone()],
            temperature: None,
            max_tokens: Some(128),
            tools: Vec::new(),
            tool_choice: None,
            web_search: false,
            options: Value::Null,
        };
        let text_only = ChatCapabilities {
            streaming: true,
            tools: false,
            vision: false,
            reasoning: false,
        };
        request.tools.push(ToolDefinition {
            name: "lookup".to_string(),
            description: None,
            parameters: json!({"type": "object"}),
        });
        assert!(matches!(
            validate_chat_request(&request, &text_only),
            Err(crate::ProviderError::UnsupportedCapability("tools"))
        ));

        let tool_capable = ChatCapabilities {
            tools: true,
            ..text_only
        };
        request.tool_choice = Some(ToolChoice::Named("missing".to_string()));
        assert!(validate_chat_request(&request, &tool_capable).is_err());
        request.tool_choice = Some(ToolChoice::Named("lookup".to_string()));
        assert!(validate_chat_request(&request, &tool_capable).is_ok());

        request.messages = vec![ChatMessage {
            role: ChatRole::User,
            content: vec![ContentPart::ImageUrl {
                url: "https://example.com/image.png".to_string(),
                media_type: Some("image/png".to_string()),
            }],
            tool_calls: Vec::new(),
            tool_result: None,
        }];
        request.tools.clear();
        request.tool_choice = None;
        assert!(matches!(
            validate_chat_request(&request, &text_only),
            Err(crate::ProviderError::UnsupportedCapability("vision"))
        ));
    }

    #[test]
    fn tool_continuation_requires_one_exact_result_per_call() {
        let calls = vec![
            crate::ToolCall {
                id: ToolCallId::new("call-1"),
                name: "lookup".to_string(),
                arguments: json!({}),
                index: Some(0),
            },
            crate::ToolCall {
                id: ToolCallId::new("call-2"),
                name: "calculate".to_string(),
                arguments: json!({}),
                index: Some(1),
            },
        ];
        let result = |id: &str, name: &str| crate::ToolResult {
            call_id: ToolCallId::new(id),
            name: name.to_string(),
            output: json!({"ok": true}),
            is_error: false,
        };

        assert!(
            validate_tool_results(
                &calls,
                &[result("call-2", "calculate"), result("call-1", "lookup")]
            )
            .is_ok()
        );
        assert!(validate_tool_results(&calls, &[result("call-1", "lookup")]).is_err());
        assert!(
            validate_tool_results(
                &calls,
                &[result("call-1", "lookup"), result("call-1", "lookup")]
            )
            .is_err()
        );
        assert!(
            validate_tool_results(
                &calls,
                &[result("call-1", "wrong"), result("call-2", "calculate")]
            )
            .is_err()
        );
    }

    #[test]
    fn known_model_capabilities_narrow_the_provider_contract() {
        let model: crate::ManifestModel = serde_json::from_value(json!({
            "id": "limited",
            "name": "Limited",
            "modelType": "text_generator",
            "capabilities": {
                "chat": {
                    "streaming": true,
                    "tools": false,
                    "vision": false,
                    "reasoning": false
                }
            },
            "metadata": {"supportsWebSearch": false}
        }))
        .unwrap();
        let mut request = ChatRequest {
            model: ModelId::new("limited"),
            messages: vec![ChatMessage {
                role: ChatRole::User,
                content: vec![ContentPart::Text {
                    text: "hello".to_string(),
                }],
                tool_calls: Vec::new(),
                tool_result: None,
            }],
            temperature: None,
            max_tokens: None,
            tools: vec![ToolDefinition {
                name: "lookup".to_string(),
                description: None,
                parameters: json!({"type": "object"}),
            }],
            tool_choice: None,
            web_search: false,
            options: Value::Null,
        };

        assert!(matches!(
            validate_model_chat_request(&request, Some(&model)),
            Err(crate::ProviderError::UnsupportedCapability("tools"))
        ));
        request.tools.clear();
        request.web_search = true;
        assert!(matches!(
            validate_model_chat_request(&request, Some(&model)),
            Err(crate::ProviderError::UnsupportedCapability("web_search"))
        ));
        assert!(validate_model_chat_request(&request, None).is_ok());
    }

    #[test]
    fn validates_configuration_against_the_declared_schema() {
        let manifest = crate::ProviderManifestV1::from_json(
            &serde_json::to_vec(&json!({
                "manifestVersion": "1.0",
                "id": "configured",
                "version": "1.0",
                "name": "Configured",
                "baseUrl": "https://api.example.com/",
                "capabilities": {},
                "configurationSchema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {"region": {"type": "string"}},
                    "required": ["region"],
                    "additionalProperties": false
                },
                "operations": {}
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            DeclarativeProvider::new(
                manifest.clone(),
                ProviderRuntimeConfig {
                    configuration: json!({"region": "eu-west"}),
                    ..Default::default()
                }
            )
            .is_ok()
        );
        assert!(
            DeclarativeProvider::new(
                manifest,
                ProviderRuntimeConfig {
                    configuration: json!({"region": 4}),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
}
