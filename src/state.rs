// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{
        azure::{AzureMultitenantValidation, build_azure_client},
        encryption::decrypt_key,
        google::build_google_client,
        oauth2_identity::OAuth2IdentityAdapter,
        provider_config::{
            OidcProviderConfiguration, build_discovered_oidc_client,
            validate_issuer_url_for_provider, validate_redirect_url_for_provider,
        },
    },
    config::setting::{ConfigError, OidcClient, Settings},
    dto::oauth::AuthProvider,
    models::{mcp_servers, messages::StopReason, sso_providers},
    services::discovery_catalog::DiscoveryCatalog,
    services::http_client::short_call_client,
    services::keyed_locks::KeyedLocks,
    services::live_models_cache::LiveModelsCache,
    services::mcp_client::McpServerClient,
    services::notifications::NotificationEvent,
    services::owner_bootstrap::ensure_bootstrap_super_admin,
    services::reply_feed::ReplyFeed,
    services::sso_egress::SsoHttpClient,
    services::{
        deployment_health::migrations_behind, sso_seed::bootstrap_sso_providers_from_env,
        sso_validation::normalize_allowed_domains,
    },
};
use anyhow::Error;
use chrono::{DateTime, Utc};
use llm_plugin::ProviderRegistry;
use reqwest::Client as ReqwestClient;
use sea_orm::{ColumnTrait, Database, DatabaseConnection, EntityTrait, QueryFilter};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, RwLock, broadcast, oneshot};
use uuid::Uuid;

pub type StreamCancellations = Arc<RwLock<StreamRegistry>>;

// Shown for a secret that is too short to abbreviate or that the viewer may not see part of.
pub const HIDDEN_SECRET: &str = "••••";

// What an edit's reply shows while it generates: its new turn in place of the conversation from
// the edited message on. The turn is still hidden in the database until the edit commits.
#[derive(Clone, Debug, PartialEq)]
pub struct EditView {
    pub request: i32,
    pub cutoff: DateTime<Utc>,
    pub message_ids: Vec<Uuid>,
}

#[derive(Default)]
pub struct StreamRegistry {
    streams: HashMap<Uuid, Arc<StreamCancel>>,
    edit_views: HashMap<Uuid, EditView>,
    feeds: HashMap<Uuid, Arc<ReplyFeed>>,
    // Counts every reply that started or stopped generating, so a reader can tell whether the
    // set changed while it read the messages.
    changes: HashMap<Uuid, Weak<AtomicU64>>,
}

impl StreamRegistry {
    fn epoch(&mut self, conversation: Uuid) -> Arc<AtomicU64> {
        if let Some(epoch) = self.changes.get(&conversation).and_then(Weak::upgrade) {
            return epoch;
        }
        self.changes.retain(|_, epoch| epoch.strong_count() > 0);
        let epoch = Arc::new(AtomicU64::new(0));
        self.changes.insert(conversation, Arc::downgrade(&epoch));
        epoch
    }

    pub fn insert(&mut self, message_id: Uuid, handle: Arc<StreamCancel>) {
        let epoch = self.epoch(handle.conversation_id);
        epoch.fetch_add(1, Ordering::Relaxed);
        let _ = handle.epoch.set(epoch);
        self.streams.insert(message_id, handle);
    }

    pub fn remove(&mut self, message_id: &Uuid) {
        self.edit_views.remove(message_id);
        self.feeds.remove(message_id);
        if let Some(handle) = self.streams.remove(message_id) {
            self.epoch(handle.conversation_id)
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    pub fn cancel_conversation(&self, conversation_id: Uuid) {
        for handle in self.streams.values() {
            if handle.conversation_id == conversation_id {
                handle.cancel(StopReason::UserCancelled);
            }
        }
    }

    fn register(
        &mut self,
        message_id: Uuid,
        conversation_id: Uuid,
        edit_request: Option<i32>,
    ) -> Arc<StreamCancel> {
        let epoch = self.epoch(conversation_id);
        epoch.fetch_add(1, Ordering::Relaxed);
        let handle = register_stream(&mut self.streams, message_id, conversation_id, edit_request);
        let _ = handle.epoch.set(epoch);
        handle
    }

    fn register_edit(
        &mut self,
        message_id: Uuid,
        conversation_id: Uuid,
        view: EditView,
    ) -> Arc<StreamCancel> {
        let handle = self.register(message_id, conversation_id, Some(view.request));
        // An older edit stopped by this one keeps its stream entry until it has saved, but must
        // never be shown again, even after this edit's reply leaves the registry.
        let streams = &self.streams;
        self.edit_views.retain(|other, other_view| {
            other_view.request >= view.request
                || streams
                    .get(other)
                    .is_none_or(|handle| handle.conversation_id != conversation_id)
        });
        let superseded = self
            .newest_edit(conversation_id)
            .is_some_and(|newest| newest.request > view.request);
        if !superseded {
            self.edit_views.insert(message_id, view);
        }
        handle
    }

    fn generating(&mut self, conversation_id: Uuid) -> GeneratingSnapshot {
        let epoch = self.epoch(conversation_id);
        GeneratingSnapshot {
            changes: epoch.load(Ordering::Relaxed),
            _epoch: epoch,
            replies: generating_in(&self.streams, conversation_id),
            edit: self.newest_edit(conversation_id),
        }
    }

    // The newest edit replying in this conversation is the one the user sees.
    fn newest_edit(&self, conversation_id: Uuid) -> Option<EditView> {
        self.edit_views
            .iter()
            .filter(|(message_id, _)| {
                self.streams
                    .get(message_id)
                    .is_some_and(|handle| handle.conversation_id == conversation_id)
            })
            .map(|(_, view)| view)
            .max_by_key(|view| view.request)
            .cloned()
    }
}

pub struct GeneratingSnapshot {
    changes: u64,
    _epoch: Arc<AtomicU64>,
    pub replies: HashSet<Uuid>,
    pub edit: Option<EditView>,
}

impl GeneratingSnapshot {
    /// Messages read between `self` and `after` match `self.replies` when no reply started or
    /// stopped in between: a reply registers before its row exists and leaves only after its
    /// final text is saved. Otherwise `None`, unless this is the last attempt: a reply that
    /// started and finished in between is the newest one and may have been read half-written,
    /// so it is reported as generating too and the next read settles it.
    pub fn settle(
        self,
        after: GeneratingSnapshot,
        newest_reply: Option<Uuid>,
        last_attempt: bool,
    ) -> Option<HashSet<Uuid>> {
        if self.changes == after.changes {
            return Some(self.replies);
        }
        last_attempt.then(|| {
            let mut replies = self.replies;
            replies.extend(after.replies);
            replies.extend(newest_reply);
            replies
        })
    }
}

pub struct AppState {
    pub database: DatabaseConnection,
    pub share_rate_limiter: crate::services::share_access::ShareRateLimiter,
    pub share_fork_slots: Arc<tokio::sync::Semaphore>,
    pub share_index_slots: Arc<tokio::sync::Semaphore>,
    pub(crate) oidc_providers: RwLock<OidcProviderCache>,
    // False when startup skipped the SSO load (schema behind); SSO changes then wait for a restart.
    pub oidc_providers_loaded: bool,
    pub req_client: ReqwestClient,
    pub sso_client: SsoHttpClient,
    pub settings: Settings,
    pub mcp_clients: RwLock<HashMap<Uuid, Arc<McpServerClient>>>,
    pub mcp_refresh_locks: crate::services::mcp_oauth::OAuthRefreshLocks,
    pub notification_hub: broadcast::Sender<NotificationEvent>,
    pub stream_cancellations: StreamCancellations,
    pub provider_registry: ProviderRegistry,
    pub live_models_cache: LiveModelsCache,
    pub discovery_catalog: DiscoveryCatalog,
    // Written while an AI engine is saved and put in memory, so a slower edit can't bring back a key
    // that was deleted in between. Read while taking an engine's provider from memory.
    pub engine_changes: RwLock<()>,
    pub source_embedding_locks: KeyedLocks<Uuid>,
}

#[derive(Clone)]
pub struct OidcProviderRuntime {
    // The row's updatedAt: a slow rebuild must not replace a newer runtime.
    pub revision: DateTime<Utc>,
    pub client: Option<AuthProtocolClient>,
    pub azure_multitenant_validation: Option<AzureMultitenantValidation>,
    pub redirect_url: String,
    pub allowed_domains: Vec<String>,
    pub is_enabled: bool,
    pub use_grengin_proxy: bool,
    pub jit_provisioning: bool,
    pub configuration: OidcProviderConfiguration,
    pub azure_public_client: Option<AzurePublicClientConfig>,
}

#[derive(Default)]
pub(crate) struct OidcProviderCache {
    runtimes: HashMap<String, OidcProviderRuntime>,
    // Unlike a runtime's revision, this still records a change after the old name is removed.
    generation: u64,
    // Keyed only by enabled provider rows, so unauthenticated lookups cannot grow it.
    retried_at: HashMap<String, Instant>,
}

const MISSING_PROVIDER_RETRY_INTERVAL: Duration = Duration::from_secs(30);

impl OidcProviderCache {
    fn take_retry_slot(&mut self, provider: &str) -> bool {
        let now = Instant::now();
        if self
            .retried_at
            .get(provider)
            .is_some_and(|at| now.duration_since(*at) < MISSING_PROVIDER_RETRY_INTERVAL)
        {
            return false;
        }
        self.retried_at.insert(provider.to_string(), now);
        true
    }

    pub(crate) fn apply_change(&mut self, updates: Vec<(String, Option<OidcProviderRuntime>)>) {
        self.generation = self.generation.wrapping_add(1);
        for (provider, runtime) in updates {
            match runtime {
                Some(runtime) => self.runtimes.insert(provider, runtime),
                None => self.runtimes.remove(&provider),
            };
        }
    }

    fn finish_refresh(
        &mut self,
        generation: u64,
        provider: String,
        runtime: Option<OidcProviderRuntime>,
    ) {
        // Scope the snapshot to the period before the database read and client rebuild.
        if self.generation != generation {
            return;
        }
        let current = self.runtimes.get(&provider);
        match (current, runtime) {
            (Some(current), Some(runtime)) if current.revision <= runtime.revision => {
                self.runtimes.insert(provider, runtime);
            }
            // Creation also uses refresh_oidc_client. Fence changes in presence in either
            // direction, without invalidating unrelated ordinary key refreshes.
            (None, Some(runtime)) => self.apply_change(vec![(provider, Some(runtime))]),
            (Some(_), None) => self.apply_change(vec![(provider, None)]),
            _ => {}
        }
    }
}

#[derive(Clone)]
pub struct AzurePublicClientConfig {
    pub client_id: String,
    pub tenant_id: String,
}

#[derive(Clone)]
pub enum AuthProtocolClient {
    Oidc(OidcClient),
    OAuth2(OAuth2IdentityAdapter),
}

pub type SharedState = Arc<AppState>;

type ToolDecision = crate::dto::chat_stream::ToolDecision;
type ElicitationAnswer = crate::services::mcp_elicitation::ElicitationAnswer;

#[derive(Default)]
struct PromptSlot<T>(std::sync::Mutex<Option<PendingAnswer<T>>>);

type AnswerCheck<T> = Box<dyn Fn(&T) -> bool + Send + Sync>;

struct PendingAnswer<T> {
    id: Uuid,
    tool_id: String,
    validate: Option<AnswerCheck<T>>,
    answer: oneshot::Sender<T>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PromptDelivery {
    Delivered,
    Closed,
    InvalidAnswer,
}

pub struct ToolPrompt<'a, T> {
    id: Uuid,
    slot: &'a PromptSlot<T>,
    answer: oneshot::Receiver<T>,
}

impl<T> PromptSlot<T> {
    fn begin(
        &self,
        tool_id: String,
        validate: Option<AnswerCheck<T>>,
    ) -> Option<ToolPrompt<'_, T>> {
        let mut pending = self.0.lock().ok()?;
        if pending.is_some() {
            return None;
        }
        let id = Uuid::new_v4();
        let (send, answer) = oneshot::channel();
        *pending = Some(PendingAnswer {
            id,
            tool_id,
            validate,
            answer: send,
        });
        Some(ToolPrompt {
            id,
            slot: self,
            answer,
        })
    }

    fn deliver(&self, id: Uuid, tool_id: &str, answer: T) -> PromptDelivery {
        let Ok(mut pending) = self.0.lock() else {
            return PromptDelivery::Closed;
        };
        let Some(matched) = pending
            .as_ref()
            .filter(|p| p.id == id && p.tool_id == tool_id)
        else {
            return PromptDelivery::Closed;
        };
        if matched
            .validate
            .as_ref()
            .is_some_and(|validate| !validate(&answer))
        {
            return PromptDelivery::InvalidAnswer;
        }
        if pending
            .take()
            .is_some_and(|p| p.answer.send(answer).is_ok())
        {
            PromptDelivery::Delivered
        } else {
            PromptDelivery::Closed
        }
    }
}

impl<T> ToolPrompt<'_, T> {
    pub fn id(&self) -> Uuid {
        self.id
    }

    pub async fn answer(mut self) -> Option<T> {
        (&mut self.answer).await.ok()
    }
}

impl<T> Drop for ToolPrompt<'_, T> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.slot.0.lock()
            && pending.as_ref().is_some_and(|p| p.id == self.id)
        {
            pending.take();
        }
    }
}

pub struct StreamCancel {
    conversation_id: Uuid,
    edit_request: Option<i32>,
    cancelled: AtomicBool,
    reason: std::sync::Mutex<Option<StopReason>>,
    notify: Notify,
    decisions: PromptSlot<ToolDecision>,
    elicitations: PromptSlot<ElicitationAnswer>,
    epoch: OnceLock<Arc<AtomicU64>>,
}

impl StreamCancel {
    pub fn new(conversation_id: Uuid) -> Self {
        Self {
            conversation_id,
            edit_request: None,
            cancelled: AtomicBool::new(false),
            reason: std::sync::Mutex::new(None),
            notify: Notify::new(),
            decisions: PromptSlot(std::sync::Mutex::new(None)),
            elicitations: PromptSlot(std::sync::Mutex::new(None)),
            epoch: OnceLock::new(),
        }
    }

    fn for_edit(conversation_id: Uuid, request: i32) -> Self {
        Self {
            edit_request: Some(request),
            ..Self::new(conversation_id)
        }
    }

    fn is_older_than(&self, request: i32) -> bool {
        self.edit_request.is_none_or(|own| own < request)
    }

    // The first reason wins, so a user stop that races an edit is still reported as a stop.
    pub fn cancel(&self, reason: StopReason) {
        if let Ok(mut current) = self.reason.lock() {
            current.get_or_insert(reason);
        }
        self.cancelled.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
    }

    pub fn reason(&self) -> Option<StopReason> {
        self.reason.lock().ok().and_then(|reason| *reason)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    pub async fn cancelled(&self) {
        // notify_waiters keeps no permit, so a cancel sent while nobody was waiting
        // (e.g. during MCP tool execution) is only visible through the flag.
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }

    pub fn begin_tool_decision(&self, tool_id: String) -> Option<ToolPrompt<'_, ToolDecision>> {
        self.decisions.begin(tool_id, None)
    }

    pub fn begin_elicitation(
        &self,
        tool_id: String,
        validator: Option<jsonschema::Validator>,
    ) -> Option<ToolPrompt<'_, ElicitationAnswer>> {
        self.elicitations.begin(
            tool_id,
            validator.map(|validator| {
                Box::new(move |answer: &ElicitationAnswer| match answer {
                    ElicitationAnswer::Accept(content) => validator.is_valid(content),
                    _ => true,
                }) as AnswerCheck<ElicitationAnswer>
            }),
        )
    }
}

impl AppState {
    pub async fn from_settings(mut settings: Settings) -> Result<SharedState, ConfigError> {
        let req_client =
            short_call_client().map_err(|e| ConfigError::ReqwestClientBuildError(e.to_string()))?;
        let sso_client = SsoHttpClient::new()
            .map_err(|e| ConfigError::ReqwestClientBuildError(e.to_string()))?;
        let database = Database::connect(&settings.auth.database_url)
            .await
            .map_err(|e| ConfigError::DbError(e.to_string()))?;
        ensure_bootstrap_super_admin(
            &database,
            settings.auth.bootstrap_super_admin_email.as_deref(),
        )
        .await
        .map_err(ConfigError::Custom)?;
        // Booting lets /health report Degraded; the SSO tables may lack this build's columns.
        let schema_behind = migrations_behind(&database).await;
        if schema_behind {
            eprintln!(
                "SSO sign-in disabled: database migrations are behind this build; run grengin-migrate up and restart"
            );
        } else {
            bootstrap_sso_providers_from_env(&database, &settings.auth.app_key)
                .await
                .map_err(ConfigError::Custom)?;
        }
        let discovery_catalog = DiscoveryCatalog::from_env(req_client.clone())
            .map_err(|error| ConfigError::Custom(error.to_string()))?;
        let _ = settings
            .load_ai_engines_from_db(&database)
            .await
            .map_err(|e| eprintln!("Loading ai engines from db error: {e}"));
        let _ = settings
            .load_embedding_config_from_db(&database)
            .await
            .map_err(|e| eprintln!("Loading embedding config from db error: {e}"));
        let (notification_hub, _) = broadcast::channel(256);
        crate::services::grengin_grant::GrenginGrant::attach_database(database.clone());
        let state = Self {
            database,
            oidc_providers: RwLock::new(OidcProviderCache::default()),
            oidc_providers_loaded: !schema_behind,
            req_client,
            sso_client,
            settings,
            mcp_clients: RwLock::new(HashMap::new()),
            share_rate_limiter: Default::default(),
            share_fork_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            share_index_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            mcp_refresh_locks: Default::default(),
            notification_hub,
            stream_cancellations: StreamCancellations::default(),
            provider_registry: ProviderRegistry::new(),
            live_models_cache: LiveModelsCache::new(),
            engine_changes: Default::default(),
            source_embedding_locks: Default::default(),
            discovery_catalog,
        };
        if !schema_behind {
            state.reload_oidc_providers().await?;
        }
        let _ = state.load_mcp_servers_from_db().await;
        let _ = crate::services::provider_runtime::load_enabled_providers(&state)
            .await
            .map_err(|error| eprintln!("Loading custom AI engines failed: {error}"));
        Ok(Arc::new(state))
    }

    #[cfg(test)]
    pub fn for_tests(database: DatabaseConnection, settings: Settings) -> SharedState {
        let req_client = short_call_client().expect("test http client");
        let sso_client = SsoHttpClient::direct_for_tests().expect("test SSO client");
        let (notification_hub, _) = broadcast::channel(16);
        Arc::new(Self {
            database,
            oidc_providers: RwLock::new(OidcProviderCache::default()),
            oidc_providers_loaded: true,
            discovery_catalog: DiscoveryCatalog::new(req_client.clone(), "http://127.0.0.1:9")
                .expect("test discovery catalog"),
            req_client,
            sso_client,
            settings,
            mcp_clients: RwLock::new(HashMap::new()),
            share_rate_limiter: Default::default(),
            share_fork_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            share_index_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            mcp_refresh_locks: Default::default(),
            notification_hub,
            stream_cancellations: StreamCancellations::default(),
            provider_registry: ProviderRegistry::new(),
            live_models_cache: LiveModelsCache::new(),
            engine_changes: Default::default(),
            source_embedding_locks: Default::default(),
        })
    }

    pub async fn loaded_enabled_oidc_providers(&self) -> HashSet<String> {
        self.oidc_providers
            .read()
            .await
            .runtimes
            .iter()
            .filter(|(_, runtime)| runtime.is_enabled)
            .map(|(provider, _)| provider.clone())
            .collect()
    }

    pub async fn check_sso_provider_is_enabled(&self, provider: &AuthProvider) -> Option<bool> {
        self.oidc_provider(provider)
            .await
            .map(|runtime| runtime.is_enabled)
    }

    pub async fn sso_jit_provisioning_enabled(&self, provider: &AuthProvider) -> bool {
        self.oidc_provider(provider)
            .await
            .map(|runtime| runtime.jit_provisioning)
            .unwrap_or(false)
    }

    pub async fn check_ai_engine_is_enabled(&self, ai_engine_key: &str) -> Option<bool> {
        let key = ai_engine_key.to_lowercase();
        self.settings
            .ai_engines_cache
            .read()
            .await
            .get(&key)
            .map(|engine| engine.is_enabled)
    }

    pub async fn register_stream_cancel(
        &self,
        message_id: Uuid,
        conversation_id: Uuid,
        edit: Option<EditView>,
        feed: Arc<ReplyFeed>,
    ) -> Arc<StreamCancel> {
        let mut registry = self.stream_cancellations.write().await;
        let handle = match edit {
            Some(view) => registry.register_edit(message_id, conversation_id, view),
            None => registry.register(message_id, conversation_id, None),
        };
        registry.feeds.insert(message_id, feed);
        handle
    }

    // The recorded events of a reply still generating here, for a page that lost its stream.
    pub async fn reply_feed(&self, message_id: Uuid) -> Option<Arc<ReplyFeed>> {
        self.stream_cancellations
            .read()
            .await
            .feeds
            .get(&message_id)
            .cloned()
    }

    pub async fn release_stream_cancel(&self, message_id: Uuid) {
        self.stream_cancellations.write().await.remove(&message_id);
    }

    pub async fn cancel_stream(&self, message_id: Uuid) -> bool {
        let guard = self.stream_cancellations.read().await;
        if let Some(handle) = guard.streams.get(&message_id) {
            handle.cancel(StopReason::UserCancelled);
            true
        } else {
            false
        }
    }

    pub async fn record_tool_decision(
        &self,
        message_id: Uuid,
        prompt_id: Uuid,
        tool_id: &str,
        decision: ToolDecision,
    ) -> PromptDelivery {
        let guard = self.stream_cancellations.read().await;
        guard
            .streams
            .get(&message_id)
            .filter(|handle| !handle.is_cancelled())
            .map_or(PromptDelivery::Closed, |handle| {
                handle.decisions.deliver(prompt_id, tool_id, decision)
            })
    }

    pub async fn record_elicitation(
        &self,
        message_id: Uuid,
        prompt_id: Uuid,
        tool_id: &str,
        answer: ElicitationAnswer,
    ) -> PromptDelivery {
        let guard = self.stream_cancellations.read().await;
        guard
            .streams
            .get(&message_id)
            .filter(|handle| !handle.is_cancelled())
            .map_or(PromptDelivery::Closed, |handle| {
                handle.elicitations.deliver(prompt_id, tool_id, answer)
            })
    }

    pub async fn generating_replies(&self, conversation_id: Uuid) -> GeneratingSnapshot {
        self.stream_cancellations
            .write()
            .await
            .generating(conversation_id)
    }

    pub async fn interrupt_older_streams(&self, conversation_id: Uuid, edit_request: i32) {
        let mut guard = self.stream_cancellations.write().await;
        interrupt_older_streams(&guard.streams, conversation_id, edit_request);
        let streams = &guard.streams;
        let removed: Vec<_> = guard
            .edit_views
            .iter()
            .filter(|(id, view)| {
                view.request < edit_request
                    && streams
                        .get(id)
                        .is_some_and(|handle| handle.conversation_id == conversation_id)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in removed {
            guard.edit_views.remove(&id);
        }
        guard.epoch(conversation_id).fetch_add(1, Ordering::Relaxed);
    }

    pub async fn get_oidc_provider_runtime(
        &self,
        provider: &AuthProvider,
    ) -> Result<OidcProviderRuntime, ConfigError> {
        self.oidc_provider(provider)
            .await
            .ok_or_else(|| ConfigError::InvalidSSoProvider(provider.into()))
    }

    pub async fn refresh_oidc_client(&self, provider: &AuthProvider) -> Result<(), Error> {
        let provider = provider.trim().to_ascii_lowercase();
        let generation = self.oidc_providers.read().await.generation;
        let model = sso_providers::Entity::find()
            .filter(sso_providers::Column::Provider.eq(&provider))
            .one(&self.database)
            .await?;
        // A failed rebuild (JWKS or discovery briefly down) keeps the working client.
        let runtime = match model {
            Some(model) => Some(self.build_oidc_provider_runtime(&model).await?),
            None => None,
        };
        self.oidc_providers
            .write()
            .await
            .finish_refresh(generation, provider, runtime);
        Ok(())
    }

    pub async fn oidc_provider(&self, provider: &str) -> Option<OidcProviderRuntime> {
        let provider = provider.trim().to_ascii_lowercase();
        let cached = self
            .oidc_providers
            .read()
            .await
            .runtimes
            .get(&provider)
            .cloned();
        match cached {
            Some(runtime) => Some(runtime),
            None => self.retry_missing_oidc_provider(&provider).await,
        }
    }

    // An enabled provider whose client failed to build at startup (discovery or JWKS down)
    // would otherwise stay unavailable until a restart or an admin edit.
    async fn retry_missing_oidc_provider(&self, provider: &str) -> Option<OidcProviderRuntime> {
        if !self.oidc_providers_loaded {
            return None;
        }
        let enabled = sso_providers::Entity::find()
            .filter(sso_providers::Column::Provider.eq(provider))
            .filter(sso_providers::Column::IsEnabled.eq(true))
            .one(&self.database)
            .await
            .ok()
            .flatten()
            .is_some();
        if !enabled || !self.oidc_providers.write().await.take_retry_slot(provider) {
            return None;
        }
        if let Err(error) = self.refresh_oidc_client(&provider.to_string()).await {
            eprintln!("Retrying OIDC provider '{provider}' failed: {error:?}");
        }
        self.oidc_providers
            .read()
            .await
            .runtimes
            .get(provider)
            .cloned()
    }

    async fn reload_oidc_providers(&self) -> Result<(), ConfigError> {
        let models = sso_providers::Entity::find()
            .all(&self.database)
            .await
            .map_err(|error| ConfigError::DbError(error.to_string()))?;
        let mut runtimes = HashMap::new();
        for model in models {
            let provider = model.provider.trim().to_ascii_lowercase();
            match self.build_oidc_provider_runtime(&model).await {
                Ok(runtime) => {
                    runtimes.insert(provider, runtime);
                }
                Err(error) => {
                    eprintln!(
                        "Skipping invalid OIDC provider '{}': {error:?}",
                        model.provider
                    );
                }
            }
        }
        self.oidc_providers.write().await.runtimes = runtimes;
        Ok(())
    }

    pub async fn build_oidc_provider_runtime(
        &self,
        model: &sso_providers::Model,
    ) -> Result<OidcProviderRuntime, Error> {
        let configuration = OidcProviderConfiguration::from_value_for_provider(
            model.configuration.as_ref(),
            &model.provider,
        )?;
        validate_issuer_url_for_provider(&model.provider, &model.issuer_url)?;
        validate_redirect_url_for_provider(&model.provider, &model.redirect_url)?;
        let (client, azure_multitenant_validation, azure_public_client) = if !model.is_enabled
            || model.use_grengin_proxy
        {
            (None, None, None)
        } else {
            let client_secret = decrypt_key(&self.settings.auth.app_key, &model.client_secret)
                .map_err(|error| anyhow::anyhow!("OIDC client secret decrypt failed: {error:?}"))?;
            match (configuration.oauth2.clone(), model.provider.as_str()) {
                (Some(profile), _) => {
                    if !profile.supports_issuer(&model.issuer_url) {
                        return Err(anyhow::anyhow!(
                            "OAuth2 issuer must be the origin of its authorization URL"
                        ));
                    }
                    (
                        Some(AuthProtocolClient::OAuth2(OAuth2IdentityAdapter::new(
                            profile,
                            model.client_id.clone(),
                            client_secret,
                            model.redirect_url.clone(),
                        )?)),
                        None,
                        None,
                    )
                }
                (None, "azure") => {
                    let tenant_id = model
                        .tenant_id
                        .clone()
                        .unwrap_or_else(|| "common".to_string());
                    let azure = build_azure_client(
                        &self.sso_client,
                        model.client_id.clone(),
                        client_secret,
                        model.redirect_url.clone(),
                        tenant_id.clone(),
                    )
                    .await?;
                    (
                        Some(AuthProtocolClient::Oidc(azure.client)),
                        azure.multitenant_validation,
                        Some(AzurePublicClientConfig {
                            client_id: model.client_id.clone(),
                            tenant_id,
                        }),
                    )
                }
                (None, "google") => {
                    let client = build_google_client(
                        &self.sso_client,
                        model.client_id.clone(),
                        client_secret,
                        model.redirect_url.clone(),
                    )
                    .await?;
                    (Some(AuthProtocolClient::Oidc(client)), None, None)
                }
                _ => {
                    let client = build_discovered_oidc_client(
                        &self.sso_client,
                        &model.issuer_url,
                        model.client_id.clone(),
                        client_secret,
                        model.redirect_url.clone(),
                    )
                    .await?;
                    (Some(AuthProtocolClient::Oidc(client)), None, None)
                }
            }
        };
        Ok(OidcProviderRuntime {
            revision: model.updated_at,
            client,
            azure_multitenant_validation,
            redirect_url: model.redirect_url.clone(),
            allowed_domains: normalize_allowed_domains(&model.allowed_domains),
            is_enabled: model.is_enabled,
            use_grengin_proxy: model.use_grengin_proxy,
            jit_provisioning: model.jit_provisioning,
            configuration,
            azure_public_client,
        })
    }

    pub async fn load_mcp_servers_from_db(&self) -> Result<(), Error> {
        let servers = mcp_servers::Entity::find()
            .all(&self.database)
            .await
            .map_err(|e| Error::msg(e.to_string()))?;
        for server in servers {
            self.load_mcp_server_in_state(&server).await;
        }
        Ok(())
    }

    async fn load_mcp_server_in_state(&self, server: &mcp_servers::Model) {
        if !server.enabled {
            self.remove_mcp_client(&server.id).await;
            return;
        }
        let db_url = self.decrypt_mcp_db_url(&server.connection_config);
        let client = McpServerClient::new(
            server.id,
            server.name.clone(),
            server.transport_type,
            server.url.clone(),
            server.connection_config.clone(),
            db_url,
        );
        let mut clients = self.mcp_clients.write().await;
        clients.insert(server.id, Arc::new(client));
        println!("{} mcp server loaded", server.name);
    }

    fn decrypt_mcp_db_url(&self, connection_config: &serde_json::Value) -> Option<String> {
        let encrypted = connection_config.get("db_url")?.as_str()?;
        match decrypt_key(&self.settings.auth.app_key, encrypted) {
            Ok(value) => Some(value),
            Err(error) => {
                eprintln!("mcp db_url decrypt failed: {:?}", error);
                None
            }
        }
    }

    pub fn get_decrypted_api_key_preview(&self, api_key: &Option<String>) -> Option<String> {
        let api_key_preview = if let Some(api_key_encrypted) = api_key {
            let key = decrypt_key(&self.settings.auth.app_key, api_key_encrypted)
                .ok()
                .unwrap_or(String::new());
            if key.is_empty() {
                Some("<empty>".to_string())
            } else {
                let keep = 4;
                let chars: Vec<char> = key.chars().collect();
                let len = chars.len();
                if len <= keep * 2 {
                    Some(HIDDEN_SECRET.to_string())
                } else {
                    let start: String = chars.iter().take(keep).collect();
                    let end: String = chars.iter().skip(len - keep).collect();
                    Some(format!("{start}...{end}"))
                }
            }
        } else {
            Some("<empty>".to_string())
        };
        return api_key_preview;
    }

    /// Update MCP client cache when server metadata changes.
    pub async fn upsert_mcp_client(&self, server: &mcp_servers::Model) {
        self.load_mcp_server_in_state(server).await;
    }

    /// Drop MCP client cache entry.
    pub async fn remove_mcp_client(&self, server_id: &Uuid) {
        let mut clients = self.mcp_clients.write().await;
        clients.remove(server_id);
    }
}

// Edits follow the same order as their claims: an edit stops the plain replies and older edits
// of its conversation, and one that finds a newer edit already replying stops itself. Deciding
// under the lock that inserts the stream makes the outcome independent of arrival order.
fn register_stream(
    streams: &mut HashMap<Uuid, Arc<StreamCancel>>,
    message_id: Uuid,
    conversation_id: Uuid,
    edit_request: Option<i32>,
) -> Arc<StreamCancel> {
    let handle = Arc::new(match edit_request {
        Some(request) => StreamCancel::for_edit(conversation_id, request),
        None => StreamCancel::new(conversation_id),
    });
    if let Some(request) = edit_request {
        let newer_edit_running = streams
            .values()
            .any(|other| other.conversation_id == conversation_id && !other.is_older_than(request));
        if newer_edit_running {
            handle.cancel(StopReason::UserEdited);
        } else {
            interrupt_older_streams(streams, conversation_id, request);
        }
    }
    streams.insert(message_id, handle.clone());
    handle
}

fn generating_in(
    streams: &HashMap<Uuid, Arc<StreamCancel>>,
    conversation_id: Uuid,
) -> HashSet<Uuid> {
    streams
        .iter()
        .filter(|(_, handle)| handle.conversation_id == conversation_id)
        .map(|(message_id, _)| *message_id)
        .collect()
}

fn interrupt_older_streams(
    streams: &HashMap<Uuid, Arc<StreamCancel>>,
    conversation_id: Uuid,
    edit_request: i32,
) -> Vec<Uuid> {
    streams
        .iter()
        .filter(|(_, handle)| {
            handle.conversation_id == conversation_id && handle.is_older_than(edit_request)
        })
        .map(|(message_id, handle)| {
            handle.cancel(StopReason::UserEdited);
            *message_id
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        OidcProviderCache, OidcProviderRuntime, PromptDelivery, StreamCancel, StreamRegistry,
        generating_in, interrupt_older_streams, register_stream,
    };
    use crate::dto::chat_stream::ToolDecision;
    use crate::models::messages::StopReason;
    use std::{collections::HashMap, sync::Arc};
    use uuid::Uuid;

    #[tokio::test]
    async fn decisions_are_delivered_once_only_to_a_waiting_matching_prompt() {
        let cancel = StreamCancel::new(Uuid::new_v4());
        let pending = cancel.begin_tool_decision("tool_1".into()).unwrap();
        let id = pending.id();
        assert_eq!(
            cancel
                .decisions
                .deliver(id, "another_tool", ToolDecision::AllowOnce),
            PromptDelivery::Closed,
        );
        assert_eq!(
            cancel.decisions.deliver(id, "tool_1", ToolDecision::Deny),
            PromptDelivery::Delivered
        );
        assert_eq!(
            cancel
                .decisions
                .deliver(id, "tool_1", ToolDecision::AllowAlways),
            PromptDelivery::Closed,
        );
        assert_eq!(pending.answer().await, Some(ToolDecision::Deny));
    }

    #[tokio::test]
    async fn an_answer_to_an_expired_question_cannot_answer_the_next_question() {
        use crate::services::mcp_elicitation::ElicitationAnswer;
        let cancel = StreamCancel::new(Uuid::new_v4());
        let first = cancel.begin_elicitation("tool_1".into(), None).unwrap();
        let first_id = first.id();
        assert!(
            tokio::time::timeout(std::time::Duration::ZERO, first.answer())
                .await
                .is_err()
        );
        let second = cancel.begin_elicitation("tool_1".into(), None).unwrap();
        assert_eq!(
            cancel
                .elicitations
                .deliver(first_id, "tool_1", ElicitationAnswer::Decline),
            PromptDelivery::Closed,
        );
        assert_eq!(
            cancel
                .elicitations
                .deliver(second.id(), "tool_1", ElicitationAnswer::Cancel),
            PromptDelivery::Delivered,
        );
        assert!(matches!(
            second.answer().await,
            Some(ElicitationAnswer::Cancel)
        ));
    }

    #[tokio::test]
    async fn invalid_elicitation_does_not_consume_the_prompt() {
        use crate::services::mcp_elicitation::ElicitationAnswer;
        use serde_json::json;
        let cancel = StreamCancel::new(Uuid::new_v4());
        let validator = jsonschema::validator_for(&json!({
            "type":"object",
            "properties":{"enabled":{"type":"boolean"},"count":{"type":"integer"}},
            "required":["enabled","count"],
        }))
        .unwrap();
        let prompt = cancel
            .begin_elicitation("tool_1".into(), Some(validator))
            .unwrap();
        let id = prompt.id();
        for invalid in [json!({}), json!({"enabled":"false", "count":0})] {
            assert_eq!(
                cancel
                    .elicitations
                    .deliver(id, "tool_1", ElicitationAnswer::Accept(invalid)),
                PromptDelivery::InvalidAnswer,
            );
        }
        let valid = json!({"enabled":false, "count":0});
        assert_eq!(
            cancel
                .elicitations
                .deliver(id, "tool_1", ElicitationAnswer::Accept(valid.clone())),
            PromptDelivery::Delivered,
        );
        assert!(
            matches!(prompt.answer().await, Some(ElicitationAnswer::Accept(body)) if body == valid)
        );
    }

    fn oidc_runtime(revision: i64, is_enabled: bool) -> OidcProviderRuntime {
        OidcProviderRuntime {
            revision: chrono::DateTime::from_timestamp(revision, 0).unwrap(),
            client: None,
            azure_multitenant_validation: None,
            redirect_url: String::new(),
            allowed_domains: Vec::new(),
            is_enabled,
            use_grengin_proxy: false,
            jit_provisioning: false,
            configuration: Default::default(),
            azure_public_client: None,
        }
    }

    #[test]
    fn missing_provider_retries_are_throttled_per_provider() {
        let mut cache = OidcProviderCache::default();
        assert!(cache.take_retry_slot("google"));
        assert!(!cache.take_retry_slot("google"));
        assert!(cache.take_retry_slot("azure"));
        cache.retried_at.insert(
            "google".to_string(),
            std::time::Instant::now() - super::MISSING_PROVIDER_RETRY_INTERVAL,
        );
        assert!(cache.take_retry_slot("google"));
    }

    #[test]
    fn oidc_cache_keeps_the_old_provider_name_removed() {
        let mut cache = OidcProviderCache::default();
        let old = oidc_runtime(1, true);
        cache.apply_change(vec![("old".to_owned(), Some(old.clone()))]);
        let before_rename = cache.generation;
        cache.apply_change(vec![
            ("old".to_owned(), None),
            ("new".to_owned(), Some(oidc_runtime(2, true))),
        ]);

        cache.finish_refresh(before_rename, "old".to_owned(), Some(old));
        assert!(!cache.runtimes.contains_key("old"));
        assert!(cache.runtimes["new"].is_enabled);
    }

    #[test]
    fn oidc_cache_ignores_absence_observed_before_creation() {
        let mut cache = OidcProviderCache::default();
        let before_creation = cache.generation;
        cache.finish_refresh(
            before_creation,
            "provider".to_owned(),
            Some(oidc_runtime(1, false)),
        );

        cache.finish_refresh(before_creation, "provider".to_owned(), None);
        assert!(!cache.runtimes["provider"].is_enabled);
    }

    #[test]
    fn oidc_cache_refreshes_current_keys_without_reverting_same_revision_policy() {
        let mut cache = OidcProviderCache::default();
        cache.apply_change(vec![("provider".to_owned(), Some(oidc_runtime(1, true)))]);
        let before_disable = cache.generation;
        cache.apply_change(vec![("provider".to_owned(), Some(oidc_runtime(1, false)))]);
        cache.finish_refresh(
            before_disable,
            "provider".to_owned(),
            Some(oidc_runtime(1, true)),
        );
        assert!(!cache.runtimes["provider"].is_enabled);

        let generation = cache.generation;
        let mut latest = oidc_runtime(1, false);
        latest.allowed_domains.push("example.com".to_owned());
        cache.finish_refresh(generation, "provider".to_owned(), Some(latest));
        assert_eq!(cache.runtimes["provider"].allowed_domains, ["example.com"]);
        assert_eq!(cache.generation, generation);
    }

    #[test]
    fn unrelated_conversations_do_not_invalidate_a_generating_snapshot() {
        let mut registry = StreamRegistry::default();
        let conversation = Uuid::new_v4();
        let before = registry.generating(conversation);
        let other = Uuid::new_v4();
        let reply = Uuid::new_v4();
        registry.register(reply, other, None);
        registry.remove(&reply);
        let result = before.settle(registry.generating(conversation), None, false);
        assert!(result.is_some_and(|generating| generating.is_empty()));
    }

    #[test]
    fn idle_conversation_epochs_are_pruned_without_losing_live_readers() {
        let mut registry = StreamRegistry::default();
        for _ in 0..100 {
            drop(registry.generating(Uuid::new_v4()));
        }
        assert!(registry.changes.len() <= 1);
        let chat = Uuid::new_v4();
        let before = registry.generating(chat);
        let reply = Uuid::new_v4();
        registry.register(reply, chat, None);
        registry.remove(&reply);
        assert!(
            before
                .settle(registry.generating(chat), None, false)
                .is_none()
        );
    }

    #[test]
    fn only_replies_still_registered_in_that_conversation_are_generating() {
        let mut streams = HashMap::new();
        let conversation = Uuid::new_v4();
        let reply = Uuid::new_v4();
        let elsewhere = Uuid::new_v4();
        register_stream(&mut streams, reply, conversation, None);
        register_stream(&mut streams, elsewhere, Uuid::new_v4(), None);
        assert_eq!(generating_in(&streams, conversation), [reply].into());
        // A stopped reply still settles its final text before it leaves the registry.
        streams[&reply].cancel(StopReason::UserCancelled);
        assert!(generating_in(&streams, conversation).contains(&reply));
        streams.remove(&reply);
        assert!(generating_in(&streams, conversation).is_empty());
    }

    #[test]
    fn deleting_a_conversation_cancels_its_plain_and_edit_replies_only() {
        let mut registry = StreamRegistry::default();
        let conversation = Uuid::new_v4();
        let edit = registry.register(Uuid::new_v4(), conversation, Some(2));
        let plain = registry.register(Uuid::new_v4(), conversation, None);
        let other = registry.register(Uuid::new_v4(), Uuid::new_v4(), None);
        registry.cancel_conversation(Uuid::new_v4());
        assert!(!edit.is_cancelled());
        assert!(!plain.is_cancelled());
        registry.cancel_conversation(conversation);
        assert_eq!(edit.reason(), Some(StopReason::UserCancelled));
        assert_eq!(plain.reason(), Some(StopReason::UserCancelled));
        assert!(!other.is_cancelled());
        assert_eq!(
            registry.streams.len(),
            3,
            "settlement still owns the handles"
        );
    }

    #[test]
    fn deleting_a_conversation_does_not_overwrite_an_existing_stop_reason() {
        let mut registry = StreamRegistry::default();
        let conversation = Uuid::new_v4();
        let reply = registry.register(Uuid::new_v4(), conversation, None);
        reply.cancel(StopReason::ProviderError);
        registry.cancel_conversation(conversation);
        assert_eq!(reply.reason(), Some(StopReason::ProviderError));
    }

    #[test]
    fn three_mid_read_edit_changes_never_return_both_turns() {
        use crate::{
            models::messages::{ChatRole, Model},
            services::chat_stream_helpers::settle_generating_read,
        };
        use chrono::{Duration, Utc};

        let conversation = Uuid::new_v4();
        let cutoff = Utc::now();
        let row = |id, role, created_at| Model {
            id,
            conversation_id: conversation,
            previous_message_id: None,
            deleted: false,
            inactive_branch: false,
            role,
            message_content: String::new(),
            model_provider: String::new(),
            model_name: String::new(),
            request_tokens: 0,
            response_tokens: 0,
            request_id: None,
            tools_calls: vec![],
            tools_results: vec![],
            created_at,
            updated_at: created_at,
            total_tokens: 0,
            latency: 0,
            cost: rust_decimal::Decimal::ZERO,
            metadata: None,
        };
        let kept = Uuid::new_v4();
        let edit_user = Uuid::new_v4();
        let edit_reply = Uuid::new_v4();
        let rows = vec![
            row(kept, ChatRole::User, cutoff - Duration::seconds(1)),
            row(Uuid::new_v4(), ChatRole::User, cutoff),
            row(Uuid::new_v4(), ChatRole::Assistant, cutoff),
            row(edit_user, ChatRole::User, cutoff + Duration::seconds(1)),
            row(
                edit_reply,
                ChatRole::Assistant,
                cutoff + Duration::seconds(1),
            ),
        ];
        for replaced_by_newer_edit in [false, true] {
            for attempt in 1..=3 {
                let mut registry = StreamRegistry::default();
                registry.register_edit(
                    edit_reply,
                    conversation,
                    super::EditView {
                        request: 1,
                        cutoff,
                        message_ids: vec![edit_user, edit_reply],
                    },
                );
                let before = registry.generating(conversation);
                let read_edit = before.edit.clone();
                if replaced_by_newer_edit {
                    registry.register_edit(
                        Uuid::new_v4(),
                        conversation,
                        super::EditView {
                            request: 2,
                            cutoff,
                            message_ids: vec![Uuid::new_v4()],
                        },
                    );
                } else {
                    registry.remove(&edit_reply);
                }
                let result = settle_generating_read(
                    rows.clone(),
                    read_edit,
                    before,
                    registry.generating(conversation),
                    attempt == 3,
                );
                if attempt < 3 {
                    assert!(result.is_none());
                } else {
                    let (shown, generating) = result.expect("bounded final read");
                    assert_eq!(
                        shown.iter().map(|row| row.id).collect::<Vec<_>>(),
                        [kept, edit_user, edit_reply]
                    );
                    assert!(generating.contains(&edit_reply));
                }
            }
        }
    }

    #[test]
    fn a_reply_that_starts_while_messages_are_read_is_never_reported_final() {
        let mut registry = StreamRegistry::default();
        let conversation = Uuid::new_v4();
        let reply = Uuid::new_v4();
        let before = registry.generating(conversation);
        // The reply registers and its row is written after the first snapshot, before the read.
        registry.register(reply, conversation, None);
        let after = registry.generating(conversation);
        let retried = registry.generating(conversation);
        assert!(!before.replies.contains(&reply));
        assert_eq!(before.settle(after, Some(reply), false), None);
        // The retry sees no change while it reads, and finds the reply generating.
        let settled = retried.settle(registry.generating(conversation), Some(reply), false);
        assert_eq!(settled, Some([reply].into()));
    }

    #[test]
    fn a_reply_that_starts_and_finishes_while_messages_are_read_stays_generating() {
        let mut registry = StreamRegistry::default();
        let conversation = Uuid::new_v4();
        let reply = Uuid::new_v4();
        let before = registry.generating(conversation);
        registry.register(reply, conversation, None);
        registry.remove(&reply);
        let after = registry.generating(conversation);
        assert!(before.replies.is_empty() && after.replies.is_empty());
        // Out of attempts, the half-read newest reply is reported generating; the next poll settles it.
        assert_eq!(
            before.settle(after, Some(reply), true),
            Some([reply].into())
        );
    }

    #[test]
    fn a_reply_that_finishes_while_messages_are_read_is_read_again() {
        let mut registry = StreamRegistry::default();
        let conversation = Uuid::new_v4();
        let reply = Uuid::new_v4();
        registry.register(reply, conversation, None);
        let before = registry.generating(conversation);
        registry.remove(&reply);
        let after = registry.generating(conversation);
        assert!(before.replies.contains(&reply));
        assert_eq!(before.settle(after, Some(reply), false), None);
        let settled = registry.generating(conversation).settle(
            registry.generating(conversation),
            Some(reply),
            false,
        );
        assert_eq!(settled, Some([].into()));
    }

    #[test]
    fn other_conversations_and_unknown_releases_do_not_invalidate_a_read() {
        let mut registry = StreamRegistry::default();
        let conversation = Uuid::new_v4();
        let before = registry.generating(conversation);
        registry.remove(&Uuid::new_v4());
        assert!(
            before
                .settle(registry.generating(conversation), None, false)
                .is_some()
        );
        let before = registry.generating(conversation);
        registry.register(Uuid::new_v4(), Uuid::new_v4(), None);
        assert!(
            before
                .settle(registry.generating(conversation), None, false)
                .is_some()
        );
    }

    #[test]
    fn cancel_records_why_the_stream_stopped() {
        let handle = StreamCancel::new(Uuid::new_v4());
        assert_eq!(handle.reason(), None);
        handle.cancel(StopReason::UserCancelled);
        assert!(handle.is_cancelled());
        assert_eq!(handle.reason(), Some(StopReason::UserCancelled));
    }

    #[test]
    fn first_cancel_reason_wins() {
        let handle = StreamCancel::new(Uuid::new_v4());
        handle.cancel(StopReason::UserCancelled);
        handle.cancel(StopReason::UserEdited);
        assert_eq!(handle.reason(), Some(StopReason::UserCancelled));
    }

    #[test]
    fn editing_cancels_only_streams_in_that_conversation() {
        let edited = Uuid::new_v4();
        let other = Uuid::new_v4();
        let in_edited = Uuid::new_v4();
        let in_other = Uuid::new_v4();
        let streams = HashMap::from([
            (in_edited, Arc::new(StreamCancel::new(edited))),
            (in_other, Arc::new(StreamCancel::new(other))),
        ]);

        let cancelled = interrupt_older_streams(&streams, edited, 1);

        assert_eq!(cancelled, vec![in_edited]);
        assert_eq!(streams[&in_edited].reason(), Some(StopReason::UserEdited));
        assert!(!streams[&in_other].is_cancelled());
    }

    #[test]
    fn an_edit_starting_to_reply_interrupts_its_conversation_but_not_itself() {
        let edited = Uuid::new_v4();
        let running = Uuid::new_v4();
        let elsewhere = Uuid::new_v4();
        let mut streams = HashMap::from([
            (running, Arc::new(StreamCancel::new(edited))),
            (elsewhere, Arc::new(StreamCancel::new(Uuid::new_v4()))),
        ]);

        let edit = register_stream(&mut streams, Uuid::new_v4(), edited, Some(1));

        assert_eq!(streams[&running].reason(), Some(StopReason::UserEdited));
        assert!(!streams[&elsewhere].is_cancelled());
        assert!(!edit.is_cancelled());
        assert_eq!(streams.len(), 3);
    }

    #[test]
    fn a_plain_reply_interrupts_nothing() {
        let conversation = Uuid::new_v4();
        let running = Uuid::new_v4();
        let mut streams = HashMap::from([(running, Arc::new(StreamCancel::new(conversation)))]);

        register_stream(&mut streams, Uuid::new_v4(), conversation, None);

        assert!(!streams[&running].is_cancelled());
    }

    #[test]
    fn a_newer_edit_registering_second_stops_the_older_one() {
        let conversation = Uuid::new_v4();
        let mut streams = HashMap::new();

        let older = register_stream(&mut streams, Uuid::new_v4(), conversation, Some(1));
        let newer = register_stream(&mut streams, Uuid::new_v4(), conversation, Some(2));

        assert_eq!(older.reason(), Some(StopReason::UserEdited));
        assert!(!newer.is_cancelled());
    }

    #[test]
    fn an_older_edit_registering_second_stops_itself_and_leaves_the_newer_one() {
        let conversation = Uuid::new_v4();
        let mut streams = HashMap::new();

        let newer = register_stream(&mut streams, Uuid::new_v4(), conversation, Some(2));
        let older = register_stream(&mut streams, Uuid::new_v4(), conversation, Some(1));

        assert_eq!(older.reason(), Some(StopReason::UserEdited));
        assert!(!newer.is_cancelled());
    }

    #[test]
    fn edits_of_other_conversations_never_interact() {
        let mut streams = HashMap::new();

        let newer = register_stream(&mut streams, Uuid::new_v4(), Uuid::new_v4(), Some(2));
        let older = register_stream(&mut streams, Uuid::new_v4(), Uuid::new_v4(), Some(1));

        assert!(!newer.is_cancelled());
        assert!(!older.is_cancelled());
    }

    #[test]
    fn an_older_image_edit_does_not_stop_a_newer_edit() {
        let conversation = Uuid::new_v4();
        let plain = Uuid::new_v4();
        let newer = Uuid::new_v4();
        let streams = HashMap::from([
            (plain, Arc::new(StreamCancel::new(conversation))),
            (newer, Arc::new(StreamCancel::for_edit(conversation, 3))),
        ]);

        let stopped = interrupt_older_streams(&streams, conversation, 2);

        assert_eq!(stopped, vec![plain]);
        assert!(!streams[&newer].is_cancelled());
    }

    #[test]
    fn the_newest_running_edit_is_the_one_shown_and_leaves_with_its_reply() {
        let conversation = Uuid::new_v4();
        let view = |request| super::EditView {
            request,
            cutoff: chrono::Utc::now(),
            message_ids: vec![Uuid::new_v4()],
        };
        let mut registry = StreamRegistry::default();
        assert_eq!(registry.generating(conversation).edit, None);
        let older = Uuid::new_v4();
        let newer = Uuid::new_v4();
        registry.register_edit(older, conversation, view(1));
        registry.register_edit(newer, conversation, view(2));
        registry.register_edit(Uuid::new_v4(), Uuid::new_v4(), view(9));
        let snapshot = registry.generating(conversation);
        assert_eq!(snapshot.edit.map(|edit| edit.request), Some(2));
        assert_eq!(snapshot.replies.len(), 2);

        registry.remove(&newer);
        let snapshot = registry.generating(conversation);
        assert_eq!(
            snapshot.edit, None,
            "the stopped older edit is never shown again"
        );
        assert_eq!(
            snapshot.replies.len(),
            1,
            "it still counts as generating until saved"
        );
        registry.remove(&older);
        assert_eq!(registry.generating(conversation).edit, None);
        assert!(
            registry.edit_views.len() == 1,
            "only the other conversation's edit remains"
        );
    }

    #[test]
    fn an_older_edit_registering_late_is_not_shown_over_a_newer_one() {
        let conversation = Uuid::new_v4();
        let view = |request| super::EditView {
            request,
            cutoff: chrono::Utc::now(),
            message_ids: vec![Uuid::new_v4()],
        };
        let mut registry = StreamRegistry::default();
        let newer = Uuid::new_v4();
        registry.register_edit(newer, conversation, view(3));
        registry.register_edit(Uuid::new_v4(), conversation, view(2));
        assert_eq!(
            registry
                .generating(conversation)
                .edit
                .map(|edit| edit.request),
            Some(3)
        );
        registry.remove(&newer);
        assert_eq!(registry.generating(conversation).edit, None);
    }
}
