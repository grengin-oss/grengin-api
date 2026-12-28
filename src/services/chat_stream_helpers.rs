// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use axum::response::sse::Event;
use chrono::Utc;
use futures_util::{Stream, StreamExt};
use llm_plugin::ProviderError;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, EntityTrait, IsolationLevel,
    QueryFilter, QueryOrder, TransactionTrait, UpdateMany, prelude::Decimal, sea_query::Expr,
};
use serde_json::Value;
use std::{collections::HashSet, convert::Infallible, sync::Arc, time::Duration};
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
    dto::{chat_stream::ResponseStopped, models::ModelInfo},
    error::{AppError, ChatStreamError, ErrorDetailVariant, ErrorResponse},
    models::{
        conversations,
        departments::ActionOnExceed,
        messages,
        messages::{ChatRole, StopReason},
        users,
    },
    services::{
        budget_allocation::{
            BudgetHealth, DepartmentBudgetStatus, get_department_budget_status,
            refresh_department_budget_available,
        },
        notifications::emit_budget_alerts,
    },
    state::{EditView, GeneratingSnapshot, SharedState, StreamCancel, StreamCancellations},
};

const CONTENT_SAVE_INTERVAL: Duration = Duration::from_millis(500);
const CLIENT_BACKPRESSURE_TIMEOUT: Duration = Duration::from_secs(5);
// The webapp sends Stop and closes the stream at the same time, so a disconnect waits this long
// for the stop request before the reply stays recorded as a network error.
const STOP_REQUEST_GRACE: Duration = Duration::from_secs(5);

pub fn model_identifiers<'a>(
    requested: &'a str,
    provider_key: &str,
    plugin_model: Option<&'a ModelInfo>,
    catalog_model: Option<&'a ModelInfo>,
) -> Vec<&'a str> {
    let mut identifiers = vec![requested];
    for model in [plugin_model, catalog_model].into_iter().flatten() {
        if model.engine.eq_ignore_ascii_case(provider_key) {
            identifiers.push(model.key.as_str());
            identifiers.push(model.name.as_str());
        }
    }
    identifiers
}

// Mirrors GET /models: an engine with an empty whitelist exposes no models.
pub fn is_model_whitelisted(whitelist: &[String], identifiers: &[&str]) -> bool {
    identifiers
        .iter()
        .filter(|identifier| !identifier.is_empty())
        .any(|identifier| whitelist.iter().any(|entry| entry == identifier))
}

pub async fn ensure_model_whitelisted(
    app_state: &SharedState,
    provider: &str,
    provider_key: &str,
    model_name: &str,
    identifiers: &[&str],
) -> Result<(), AppError> {
    let whitelist = app_state
        .settings
        .get_ai_engine_whitelist(provider_key)
        .await
        .unwrap_or_default();
    if is_model_whitelisted(&whitelist, identifiers) {
        Ok(())
    } else {
        Err(AppError::DepartmentModelNotAllowed {
            provider: provider.to_string(),
            model: model_name.to_string(),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DepartmentBudgetGate {
    Open,
    Warn,
    Block,
}

pub fn department_budget_gate(
    allocated: Decimal,
    available: Decimal,
    action_on_exceed: &ActionOnExceed,
) -> DepartmentBudgetGate {
    if !BudgetHealth::is_exhausted(allocated, available) {
        return DepartmentBudgetGate::Open;
    }
    match action_on_exceed {
        ActionOnExceed::Warn => DepartmentBudgetGate::Warn,
        ActionOnExceed::Block => DepartmentBudgetGate::Block,
    }
}

pub async fn department_budget_status(
    db: &DatabaseConnection,
    department_id: Uuid,
    pending: Decimal,
) -> Result<(DepartmentBudgetGate, Decimal, bool), AppError> {
    let status = get_department_budget_status(db, department_id, pending)
        .await
        .map_err(|e| {
            eprintln!("get department budget status error: {e}");
            AppError::DbTimeout
        })?;
    Ok((
        budget_status_gate(&status),
        status.available,
        status.allocated > Decimal::ZERO,
    ))
}

pub fn budget_status_gate(status: &DepartmentBudgetStatus) -> DepartmentBudgetGate {
    if status.blocked_by.is_some() {
        DepartmentBudgetGate::Block
    } else {
        department_budget_gate(status.allocated, status.available, &status.action_on_exceed)
    }
}

// `price_per_image` is given only for an image request, which is the one kind charged by it.
pub fn ensure_budget_pricing(
    budget_configured: bool,
    model: Option<&ModelInfo>,
    price_per_image: Option<f64>,
) -> Result<(), AppError> {
    if !budget_configured {
        return Ok(());
    }
    let valid = |value: f64| value.is_finite() && value >= 0.0;
    let valid_rate = |rate: Option<f64>| rate.is_some_and(valid);
    // Embedders bill input only; images need their own output rate (the text rate would undercharge
    // them) or a price per image, which then is all the provider bills, while image input falls
    // back to the text input rate. No set rate may be negative.
    let priced = model.is_some_and(|model| {
        let optional_rates_valid = [
            model.output_token_rate,
            model.cached_input_token_rate,
            model.cache_creation_token_rate,
            model.image_input_token_rate,
            model.image_cached_input_token_rate,
            model.image_output_token_rate,
            price_per_image,
        ]
        .into_iter()
        .all(|rate| rate.is_none_or(valid));
        let priced_per_image = model.model_type == crate::dto::models::ModelType::ImageGenerator
            && model.image_output_token_rate.is_none()
            && price_per_image.is_some();
        let output_priced = match model.model_type {
            crate::dto::models::ModelType::TextEmbedder => true,
            crate::dto::models::ModelType::ImageGenerator => {
                priced_per_image || valid_rate(model.image_output_token_rate)
            }
            _ => valid_rate(model.output_token_rate),
        };
        let output_required = model.model_type != crate::dto::models::ModelType::TextEmbedder;
        let input_priced = match model.input_token_rate {
            Some(rate) => valid(rate),
            None => priced_per_image,
        };
        input_priced
            && optional_rates_valid
            && output_priced
            && crate::services::model_pricing::tiers_valid(&model.pricing_tiers, output_required)
    });
    if priced {
        Ok(())
    } else {
        Err(AppError::ValidationMissingField {
            field: "model_pricing",
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ToolRoundOutcome {
    Continue,
    Finish,
    ReportCancel,
}

pub fn next_tool_round(
    cancelled: bool,
    oauth_required: bool,
    has_tool_results: bool,
) -> ToolRoundOutcome {
    if cancelled {
        ToolRoundOutcome::ReportCancel
    } else if oauth_required || !has_tool_results {
        ToolRoundOutcome::Finish
    } else {
        ToolRoundOutcome::Continue
    }
}

// A reply keeps generating when its client goes away (a page refresh, a closed tab), instead
// of being stopped as a network error; the reloaded chat reads it back. That includes an edit's
// reply: GET /chat shows the edit while it generates and it becomes the version once complete.
// Stop still cancels it.
pub fn deliver_reply<S>(
    events: S,
) -> std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>
where
    S: Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    Box::pin(detach_from_client(events))
}

pub fn detach_from_client<S>(events: S) -> impl Stream<Item = Result<Event, Infallible>> + Send
where
    S: Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    let (sender, receiver) = tokio::sync::mpsc::channel(32);
    tokio::spawn(async move {
        let mut sender = Some(sender);
        let mut events = std::pin::pin!(events);
        while let Some(event) = events.next().await {
            if let Some(active) = sender.as_ref()
                && !matches!(
                    tokio::time::timeout(CLIENT_BACKPRESSURE_TIMEOUT, active.send(event)).await,
                    Ok(Ok(()))
                )
            {
                // End the stalled transport; generation and the resumable feed keep advancing.
                sender = None;
            }
        }
    });
    futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|event| (event, receiver))
    })
}

pub fn persistence_error_event_data() -> String {
    let (_, detail) = AppError::DbTimeout.to_detail();
    serde_json::to_string(&ErrorResponse {
        detail: ErrorDetailVariant::Rich(detail),
    })
    .unwrap_or_else(|_| "{}".to_string())
}

const GENERATING_READ_ATTEMPTS: usize = 3;

/// The conversation's messages, oldest first, with the replies still generating among them.
pub async fn messages_with_generating(
    state: &SharedState,
    conversation_id: Uuid,
) -> Result<(Vec<messages::Model>, HashSet<Uuid>), AppError> {
    for attempt in 1..=GENERATING_READ_ATTEMPTS {
        let before = state.generating_replies(conversation_id).await;
        let txn = state
            .database
            .begin_with_config(Some(IsolationLevel::RepeatableRead), None)
            .await
            .map_err(|_| AppError::DbTimeout)?;
        let edit = match before.edit.clone() {
            Some(edit) => current_edit(&txn, conversation_id, edit).await?,
            None => None,
        };
        let shown = match &edit {
            Some(edit) => Condition::any()
                .add(messages::Column::Deleted.eq(false))
                .add(messages::Column::Id.is_in(edit.message_ids.iter().copied())),
            None => Condition::all().add(messages::Column::Deleted.eq(false)),
        };
        let rows = messages::Entity::find()
            .filter(messages::Column::ConversationId.eq(conversation_id))
            .filter(shown)
            .order_by_asc(messages::Column::CreatedAt)
            .all(&txn)
            .await
            .map_err(|error| {
                eprintln!("{error}");
                AppError::DbTimeout
            })?;
        txn.commit().await.map_err(|_| AppError::DbTimeout)?;
        let after = state.generating_replies(conversation_id).await;
        if let Some(result) = settle_generating_read(
            rows,
            edit,
            before,
            after,
            attempt == GENERATING_READ_ATTEMPTS,
        ) {
            return Ok(result);
        }
    }
    unreachable!("the last attempt always settles")
}

pub(crate) fn settle_generating_read(
    mut rows: Vec<messages::Model>,
    edit: Option<EditView>,
    before: GeneratingSnapshot,
    after: GeneratingSnapshot,
    last_attempt: bool,
) -> Option<(Vec<messages::Model>, HashSet<Uuid>)> {
    let newest_reply = rows
        .iter()
        .rev()
        .find(|row| row.role == ChatRole::Assistant)
        .map(|row| row.id);
    let generating = before.settle(after, newest_reply, last_attempt)?;
    if let Some(edit) = &edit {
        show_running_edit(&mut rows, edit);
    }
    Some((rows, generating))
}

// An edit can still become the shown version only while no newer edit has claimed the
// conversation (a branch switch claims too). The claim lives in Postgres, so this holds even when
// the newer edit already finished and left the registry before this one registered. Requests that
// were numbered but rejected before replying never claim, so they hide nothing.
async fn current_edit<C: ConnectionTrait>(
    db: &C,
    conversation_id: Uuid,
    edit: EditView,
) -> Result<Option<EditView>, AppError> {
    let conversation = conversations::Entity::find_by_id(conversation_id)
        .one(db)
        .await
        .map_err(|error| {
            eprintln!("edit claim lookup error: {error}");
            AppError::DbTimeout
        })?;
    Ok(conversation
        .is_some_and(|conversation| still_current(&edit, conversation.edit_claim))
        .then_some(edit))
}

fn still_current(edit: &EditView, latest_claim: Option<i32>) -> bool {
    latest_claim.is_none_or(|claim| edit.request >= claim)
}

// While an edit's reply generates, its turn (still hidden until it commits) is shown in place of
// everything from the edited message on, exactly as the commit will swap them.
fn show_running_edit(rows: &mut Vec<messages::Model>, edit: &EditView) {
    rows.retain(|row| edit.message_ids.contains(&row.id) || row.created_at < edit.cutoff);
}

pub struct ContentCheckpoint {
    db: DatabaseConnection,
    message_id: Uuid,
    cancel: Arc<StreamCancel>,
    registry: StreamCancellations,
    last_saved_at: Option<Instant>,
    unsaved: Option<String>,
    stop_reason_if_dropped: Option<StopReason>,
}

impl ContentCheckpoint {
    pub fn new(
        db: DatabaseConnection,
        message_id: Uuid,
        cancel: Arc<StreamCancel>,
        registry: StreamCancellations,
    ) -> Self {
        Self {
            db,
            message_id,
            cancel,
            registry,
            last_saved_at: None,
            unsaved: None,
            stop_reason_if_dropped: Some(StopReason::NetworkError),
        }
    }

    // The reply's final state was saved, including any stop reason, so dropping the stream
    // afterwards must not mark it as interrupted.
    pub fn finish(&mut self) {
        self.stop_reason_if_dropped = None;
    }

    pub fn fail_with(&mut self, reason: StopReason) {
        self.stop_reason_if_dropped = Some(reason);
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.last_saved_at
            .is_none_or(|last| now.saturating_duration_since(last) >= CONTENT_SAVE_INTERVAL)
    }

    pub fn saved(&mut self, now: Instant) {
        self.last_saved_at = Some(now);
        self.unsaved = None;
    }

    pub fn defer(&mut self, content: &str) {
        content.clone_into(self.unsaved.get_or_insert_default());
    }
}

// Runs however the stream ends, after everything it did (an edit's commit included), so the
// reply can be cancelled until then. A stream dropped mid-reply (client disconnect, or a
// failure that ended it early) also keeps its latest text and is marked as stopped.
impl Drop for ContentCheckpoint {
    fn drop(&mut self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(settle_reply(
            self.db.clone(),
            self.message_id,
            self.unsaved.take(),
            self.stop_reason_if_dropped.take(),
            self.cancel.clone(),
            self.registry.clone(),
            STOP_REQUEST_GRACE,
        ));
    }
}

async fn settle_reply(
    db: DatabaseConnection,
    message_id: Uuid,
    content: Option<String>,
    dropped_reason: Option<StopReason>,
    cancel: Arc<StreamCancel>,
    registry: StreamCancellations,
    grace: Duration,
) {
    let reason = reason_when_dropped(dropped_reason, cancel.reason());
    if content.is_some() || reason.is_some() {
        save_interrupted_reply(&db, message_id, content, reason).await;
    }
    if reason == Some(StopReason::NetworkError)
        && let Some(requested) = stop_request_within(&cancel, grace).await
    {
        save_interrupted_reply(&db, message_id, None, Some(requested)).await;
    }
    registry.write().await.remove(&message_id);
}

// A stop the user asked for explains a disconnect; it never replaces a reason the stream
// recorded itself, and a reply that finished stays finished.
fn reason_when_dropped(
    dropped_reason: Option<StopReason>,
    requested: Option<StopReason>,
) -> Option<StopReason> {
    match dropped_reason {
        Some(StopReason::NetworkError) => requested.or(dropped_reason),
        other => other,
    }
}

async fn stop_request_within(cancel: &StreamCancel, grace: Duration) -> Option<StopReason> {
    tokio::time::timeout(grace, cancel.cancelled())
        .await
        .ok()
        .and_then(|_| cancel.reason())
}

// Runs after every charged reply, including one whose save failed after the charge, so the
// department's available budget and its alerts never lag behind the ledger.
pub async fn refresh_spender_budget(state: &SharedState, user_id: Uuid) {
    let department_id = match users::Entity::find_by_id(user_id)
        .one(&state.database)
        .await
    {
        Ok(Some(user)) => user.department_id,
        Ok(None) => None,
        Err(error) => {
            eprintln!("budget refresh user lookup error: {error}");
            None
        }
    };
    let Some(department_id) = department_id else {
        return;
    };
    if let Err(error) = refresh_department_budget_available(&state.database, department_id).await {
        eprintln!("refresh budget available error: {error}");
    } else if let Err(error) = emit_budget_alerts(state, department_id).await {
        eprintln!("emit budget alert error: {error:?}");
    }
}

pub async fn record_stop_reason(db: &DatabaseConnection, message_id: Uuid, reason: StopReason) {
    save_interrupted_reply(db, message_id, None, Some(reason)).await;
}

async fn save_interrupted_reply(
    db: &DatabaseConnection,
    message_id: Uuid,
    content: Option<String>,
    reason: Option<StopReason>,
) {
    if let Err(error) = interrupted_reply_update(message_id, content, reason)
        .exec(db)
        .await
    {
        eprintln!("interrupted assistant reply save error: {error}");
    }
}

fn interrupted_reply_update(
    message_id: Uuid,
    content: Option<String>,
    reason: Option<StopReason>,
) -> UpdateMany<messages::Entity> {
    let mut update = messages::Entity::update_many()
        .col_expr(messages::Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(messages::Column::Id.eq(message_id));
    if let Some(content) = content {
        update = update.col_expr(messages::Column::MessageContent, Expr::value(content));
    }
    if let Some(reason) = reason {
        // SeaQuery has no jsonb merge, and the other metadata keys must be kept.
        update = update.col_expr(
            messages::Column::Metadata,
            Expr::cust_with_values(
                r#"COALESCE("metadata", '{}'::jsonb) || jsonb_build_object('stopReason', $1::text)"#,
                [reason.as_str()],
            ),
        );
    }
    update
}

pub fn with_stop_reason(metadata: Option<Value>, reason: StopReason) -> Value {
    let mut map = match metadata {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    map.insert(
        StopReason::METADATA_KEY.to_string(),
        Value::String(reason.as_str().to_string()),
    );
    Value::Object(map)
}

// A provider that couldn't be reached or dropped the connection is a network problem;
// anything it answered with is the provider's.
pub fn stop_reason_for_provider_error(error: &ProviderError) -> StopReason {
    match error.underlying() {
        ProviderError::Transport(_) | ProviderError::StreamEnded => StopReason::NetworkError,
        _ => StopReason::ProviderError,
    }
}

pub fn access_refused_event_data(provider: &str, refusal: &AppError) -> String {
    let response = match refusal {
        AppError::DepartmentBudgetExceeded | AppError::DepartmentModelNotAllowed { .. } => {
            ErrorResponse {
                detail: ErrorDetailVariant::Rich(refusal.to_detail().1),
            }
        }
        _ => ChatStreamError::ProviderError {
            provider: provider.to_string(),
            message: "Model access changed".into(),
        }
        .to_response(),
    };
    serde_json::to_string(&response).unwrap_or_else(|_| "{}".to_string())
}

pub fn response_stopped_event_data(message_id: Uuid, reason: StopReason) -> String {
    serde_json::to_string(&ResponseStopped {
        message_id,
        stop_reason: reason,
    })
    .unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stalled_original_connection_cannot_block_generation() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let progress = count.clone();
        let events = futures_util::stream::iter(0..200).map(move |_| {
            progress.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Event::default().data("delta"))
        });
        let original = deliver_reply(events);
        tokio::time::timeout(
            CLIENT_BACKPRESSURE_TIMEOUT + Duration::from_secs(2),
            async {
                while count.load(std::sync::atomic::Ordering::Relaxed) < 200 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            },
        )
        .await
        .expect("a full browser queue must detach, not freeze generation");
        let buffered: Vec<_> = original.collect().await;
        assert_eq!(buffered.len(), 32, "the stalled transport eventually ends");
    }

    #[tokio::test]
    async fn a_temporarily_slow_reader_receives_every_event_without_detaching() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let progress = count.clone();
        let events = futures_util::stream::iter(0..200).map(move |index| {
            progress.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Event::default().data(index.to_string()))
        });
        let client = deliver_reply(events);
        tokio::time::timeout(Duration::from_secs(2), async {
            while count.load(std::sync::atomic::Ordering::Relaxed) < 33 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fill the outgoing queue before simulating a slow reader");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let received: Vec<_> = tokio::time::timeout(
            CLIENT_BACKPRESSURE_TIMEOUT + Duration::from_secs(2),
            client.collect(),
        )
        .await
        .expect("the recovered reader must finish");
        assert_eq!(received.len(), 200);
        for (index, event) in received.iter().enumerate() {
            assert_eq!(
                format!("{:?}", event.as_ref().unwrap()),
                format!("{:?}", Event::default().data(index.to_string()))
            );
        }
    }
    use crate::dto::models::ModelType;

    #[tokio::test]
    async fn a_reply_keeps_generating_after_its_client_disconnects() {
        let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = produced.clone();
        let reply = async_stream::stream! {
            for chunk in 0..100 {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::task::yield_now().await;
                yield Ok::<_, Infallible>(Event::default().data(chunk.to_string()));
            }
        };
        let mut client = Box::pin(detach_from_client(reply));
        assert!(client.next().await.is_some());
        drop(client);
        for _ in 0..1000 {
            if produced.load(std::sync::atomic::Ordering::SeqCst) == 100 {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("reply stopped after the client disconnected");
    }

    #[tokio::test]
    async fn every_reply_including_an_edit_keeps_generating_after_its_client_leaves() {
        let produced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = produced.clone();
        let reply = async_stream::stream! {
            for chunk in 0..100 {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::task::yield_now().await;
                yield Ok::<_, Infallible>(Event::default().data(chunk.to_string()));
            }
        };
        let mut client = deliver_reply(reply);
        assert!(client.next().await.is_some());
        drop(client);
        for _ in 0..1000 {
            tokio::task::yield_now().await;
        }
        assert_eq!(produced.load(std::sync::atomic::Ordering::SeqCst), 100);
    }

    fn edit_view(request: i32) -> EditView {
        EditView {
            request,
            cutoff: Utc::now(),
            message_ids: vec![Uuid::new_v4()],
        }
    }

    #[test]
    fn an_edit_is_shown_until_a_newer_edit_claims_the_conversation() {
        assert!(still_current(&edit_view(1), None), "not claimed yet");
        assert!(still_current(&edit_view(1), Some(1)), "its own claim");
        assert!(still_current(&edit_view(2), Some(1)), "about to claim");
        assert!(
            !still_current(&edit_view(1), Some(2)),
            "a newer edit claimed, even if it already finished"
        );
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable, migrated database)"]
    async fn a_rejected_newer_edit_leaves_the_running_edit_shown_and_a_claimed_one_hides_it() {
        use crate::services::message_helpers::{begin_pending_edit, prepare_message_edit};
        use sea_orm::{ActiveModelTrait, ConnectionTrait, Database, IntoActiveModel};

        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("fixture database");
        let (user, chat, message) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{user}', 'active', 'edit-fence-{user}@example.invalid', true, false, now(), now(), now())"#
        ))
        .await
        .expect("fixture user");
        let now = Utc::now();
        conversations::Model {
            id: chat,
            user_id: user,
            title: None,
            model_provider: "openai".into(),
            model_name: "gpt-test".into(),
            created_at: now,
            updated_at: now,
            last_message_at: None,
            archived_at: None,
            message_count: 1,
            total_tokens: 0,
            total_cost: Decimal::ZERO,
            metadata: None,
            pinned: false,
            edit_requests: 0,
            edit_claim: None,
        }
        .into_active_model()
        .insert(&db)
        .await
        .expect("fixture conversation");
        messages::Model {
            id: message,
            conversation_id: chat,
            previous_message_id: None,
            deleted: false,
            inactive_branch: false,
            role: ChatRole::User,
            message_content: "question".into(),
            model_provider: "openai".into(),
            model_name: "gpt-test".into(),
            request_tokens: 0,
            response_tokens: 0,
            request_id: None,
            tools_calls: Vec::new(),
            tools_results: Vec::new(),
            created_at: now,
            updated_at: now,
            total_tokens: 0,
            latency: 0,
            cost: Decimal::ZERO,
            metadata: None,
        }
        .into_active_model()
        .insert(&db)
        .await
        .expect("fixture message");
        let input = || {
            serde_json::from_value::<crate::dto::chat_stream::ChatInput>(serde_json::json!({
                "provider": "openai",
                "model_name": "gpt-test",
                "messages": [],
            }))
            .unwrap()
        };
        let start_edit = || async {
            let pending = prepare_message_edit(&db, user, chat, message, &mut input())
                .await
                .expect("edit numbered");
            begin_pending_edit(chat, Some(pending)).expect("edit of this conversation")
        };

        let mut running = start_edit().await;
        running.claim(&db).await.expect("claim");
        let shown = running.view();
        // Numbered, then refused (for example an invalid provider) before it replied.
        let _rejected = start_edit().await;
        assert!(running.is_current(&db).await.unwrap());
        assert_eq!(
            current_edit(&db, chat, shown.clone()).await.unwrap(),
            Some(shown.clone()),
            "a rejected newer request must not hide the running edit"
        );

        let mut newer = start_edit().await;
        newer.claim(&db).await.expect("claim");
        assert!(
            !running.is_current(&db).await.unwrap(),
            "a late registration must check the durable fence even after the newer stream left"
        );
        assert!(newer.is_current(&db).await.unwrap());
        let plain = crate::services::message_branches::claim_plain_turn(&db, chat)
            .await
            .unwrap();
        assert!(plain > newer.request());
        assert!(
            !newer.is_current(&db).await.unwrap(),
            "a plain turn must supersede a still-running edit"
        );
        assert_eq!(
            current_edit(&db, chat, shown).await.unwrap(),
            None,
            "a newer claimed edit hides it, even once the newer one has finished"
        );
    }

    #[test]
    fn a_running_edit_replaces_the_conversation_from_the_edited_message() {
        let cutoff = Utc::now();
        let earlier = cutoff - chrono::Duration::seconds(10);
        let later = cutoff + chrono::Duration::seconds(5);
        let row = |id: Uuid, created_at| messages::Model {
            id,
            conversation_id: Uuid::nil(),
            previous_message_id: None,
            role: ChatRole::User,
            deleted: false,
            inactive_branch: false,
            message_content: String::new(),
            model_provider: String::new(),
            model_name: String::new(),
            request_id: None,
            request_tokens: 0,
            response_tokens: 0,
            tools_calls: Vec::new(),
            tools_results: Vec::new(),
            created_at,
            updated_at: created_at,
            total_tokens: 0,
            latency: 0,
            cost: Decimal::ZERO,
            metadata: None,
        };
        let (kept, edited, old_reply, edit_user, edit_reply) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let mut rows = vec![
            row(kept, earlier),
            row(edited, cutoff),
            row(old_reply, cutoff + chrono::Duration::seconds(1)),
            row(edit_user, later),
            row(edit_reply, later),
        ];
        let edit = EditView {
            request: 3,
            cutoff,
            message_ids: vec![edit_user, edit_reply],
        };
        show_running_edit(&mut rows, &edit);
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [kept, edit_user, edit_reply]
        );
    }

    pub(crate) fn model(engine: &str, key: &str, name: &str) -> ModelInfo {
        ModelInfo {
            starter: false,
            launch_date: None,
            key: key.to_string(),
            name: name.to_string(),
            engine: engine.to_string(),
            model_type: ModelType::TextGenerator,
            specialty: "general".to_string(),
            summaries: None,
            summary: None,
            recommended: false,
            r#default: false,
            price_tier: None,
            comment: None,
            input_token_rate: None,
            output_token_rate: None,
            image_input_token_rate: None,
            image_cached_input_token_rate: None,
            image_output_token_rate: None,
            cached_input_token_rate: None,
            cache_creation_token_rate: None,
            pricing_tiers: Vec::new(),
            max_input_tokens: None,
            max_output_tokens: None,
            supports_streaming: true,
            supports_tools: false,
            supports_reasoning: false,
            supports_vision: false,
            supports_audio: false,
            supports_video: false,
            supports_pdf_native: false,
            supports_web_search: false,
            supports_multiple_images: false,
            max_images: None,
            dimensions: None,
            price_per_image: None,
        }
    }

    fn whitelist(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| entry.to_string()).collect()
    }

    #[test]
    fn configured_budgets_refuse_unknown_and_partly_priced_models() {
        assert!(ensure_budget_pricing(true, None, None).is_err());
        let mut info = model("custom", "model", "Model");
        assert!(ensure_budget_pricing(true, Some(&info), None).is_err());
        info.input_token_rate = Some(1.0);
        assert!(ensure_budget_pricing(true, Some(&info), None).is_err());
        info.output_token_rate = Some(2.0);
        assert!(ensure_budget_pricing(true, Some(&info), None).is_ok());
    }

    #[test]
    fn explicit_free_models_and_unbudgeted_departments_are_supported() {
        assert!(ensure_budget_pricing(false, None, None).is_ok());
        let mut info = model("local", "model", "Model");
        info.input_token_rate = Some(0.0);
        info.output_token_rate = Some(0.0);
        assert!(ensure_budget_pricing(true, Some(&info), None).is_ok());
    }

    #[test]
    fn invalid_rates_cannot_bypass_budget_accounting() {
        for rate in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            let mut info = model("custom", "model", "Model");
            info.input_token_rate = Some(rate);
            info.output_token_rate = Some(1.0);
            assert!(ensure_budget_pricing(true, Some(&info), None).is_err());
        }
    }

    #[test]
    fn a_long_context_tier_missing_a_rate_cannot_bypass_budget_accounting() {
        let mut info = model("custom", "model", "Model");
        info.input_token_rate = Some(1.0);
        info.output_token_rate = Some(2.0);
        let tier = crate::dto::models::PricingTier {
            above_input_tokens: 200_000,
            input_token_rate: Some(2.0),
            output_token_rate: None,
            cached_input_token_rate: None,
            cache_creation_token_rate: None,
        };
        info.pricing_tiers = vec![tier.clone()];
        assert!(ensure_budget_pricing(true, Some(&info), None).is_err());
        info.pricing_tiers = vec![crate::dto::models::PricingTier {
            output_token_rate: Some(3.0),
            ..tier
        }];
        assert!(ensure_budget_pricing(true, Some(&info), None).is_ok());
    }

    #[test]
    fn image_budgets_require_the_rates_used_by_image_accounting() {
        let mut info = model("custom", "image", "Image");
        info.model_type = ModelType::ImageGenerator;
        info.input_token_rate = Some(1.0);
        info.output_token_rate = Some(2.0);
        assert!(ensure_budget_pricing(true, Some(&info), None).is_err());
        info.image_output_token_rate = Some(4.0);
        assert!(ensure_budget_pricing(true, Some(&info), None).is_ok());
        info.output_token_rate = None;
        assert!(ensure_budget_pricing(true, Some(&info), None).is_ok());
        info.image_input_token_rate = Some(-3.0);
        assert!(ensure_budget_pricing(true, Some(&info), None).is_err());
        info.image_input_token_rate = Some(3.0);
        info.cached_input_token_rate = Some(f64::NAN);
        assert!(ensure_budget_pricing(true, Some(&info), None).is_err());
    }

    #[test]
    fn image_budgets_accept_a_price_per_image() {
        let mut info = model("custom", "image", "Image");
        info.model_type = ModelType::ImageGenerator;
        let check = |info: &ModelInfo, price| ensure_budget_pricing(true, Some(info), price);
        assert!(check(&info, None).is_err());
        assert!(check(&info, Some(0.04)).is_ok());
        for invalid in [-0.04, f64::NAN, f64::INFINITY] {
            assert!(check(&info, Some(invalid)).is_err());
        }
        info.image_output_token_rate = Some(30.0);
        assert!(
            check(&info, Some(0.04)).is_err(),
            "reported output is charged by token, so input needs a rate too"
        );
        info.model_type = ModelType::TextGenerator;
        info.image_output_token_rate = None;
        assert!(check(&info, Some(0.04)).is_err());
    }

    #[test]
    fn embedder_budgets_need_only_the_input_rate() {
        let mut info = model("custom", "embed", "Embed");
        info.model_type = ModelType::TextEmbedder;
        assert!(ensure_budget_pricing(true, Some(&info), None).is_err());
        info.input_token_rate = Some(0.02);
        assert!(ensure_budget_pricing(true, Some(&info), None).is_ok());
    }

    fn checkpoint() -> ContentCheckpoint {
        ContentCheckpoint::new(
            DatabaseConnection::Disconnected,
            Uuid::from_u128(5),
            Arc::new(StreamCancel::new(Uuid::nil())),
            StreamCancellations::default(),
        )
    }

    #[test]
    fn a_dropped_stream_is_marked_as_a_network_interruption_by_default() {
        let mut checkpoint = checkpoint();
        assert_eq!(
            checkpoint.stop_reason_if_dropped,
            Some(StopReason::NetworkError)
        );
        checkpoint.stop_reason_if_dropped = None;
    }

    #[test]
    fn a_finished_reply_is_not_marked_when_the_stream_is_dropped() {
        let mut checkpoint = checkpoint();
        checkpoint.finish();
        assert_eq!(checkpoint.stop_reason_if_dropped, None);
    }

    #[test]
    fn a_failure_that_ends_the_stream_keeps_its_own_reason() {
        let mut checkpoint = checkpoint();
        checkpoint.fail_with(StopReason::ServerError);
        assert_eq!(
            checkpoint.stop_reason_if_dropped,
            Some(StopReason::ServerError)
        );
        checkpoint.stop_reason_if_dropped = None;
    }

    #[test]
    fn interrupted_reply_update_keeps_other_metadata_and_saves_the_text() {
        use sea_orm::{DbBackend, QueryTrait};
        let sql = interrupted_reply_update(
            Uuid::from_u128(5),
            Some("partial answer".to_string()),
            Some(StopReason::NetworkError),
        )
        .build(DbBackend::Postgres)
        .to_string();

        assert!(
            sql.contains(r#"COALESCE("metadata", '{}'::jsonb) ||"#),
            "{sql}"
        );
        assert!(
            sql.contains("jsonb_build_object('stopReason', 'network_error'"),
            "{sql}"
        );
        assert!(sql.contains("'partial answer'"), "{sql}");
        assert!(
            sql.contains(&format!(r#""id" = '{}'"#, Uuid::from_u128(5))),
            "{sql}"
        );
    }

    #[test]
    fn stop_reason_is_merged_into_existing_metadata() {
        let metadata = serde_json::json!({"webSearch": true, "cancelled": true});
        let merged = with_stop_reason(Some(metadata), StopReason::UserEdited);
        assert_eq!(merged["webSearch"], true);
        assert_eq!(merged["cancelled"], true);
        assert_eq!(merged["stopReason"], "user_edited");
        assert_eq!(
            with_stop_reason(None, StopReason::ProviderError)["stopReason"],
            "provider_error"
        );
    }

    #[test]
    fn unreachable_or_dropped_providers_are_network_errors() {
        for (error, reason, class) in [
            (
                ProviderError::Transport("connection reset".into()),
                StopReason::NetworkError,
                "transport",
            ),
            (
                ProviderError::StreamEnded,
                StopReason::NetworkError,
                "stream_ended",
            ),
            (
                ProviderError::QuotaExhausted,
                StopReason::ProviderError,
                "quota_exhausted",
            ),
            (
                ProviderError::PaymentRequired,
                StopReason::ProviderError,
                "payment_required",
            ),
        ] {
            assert_eq!(stop_reason_for_provider_error(&error), reason);
            let wrapped = ProviderError::NonReplayable(Box::new(error));
            assert_eq!(stop_reason_for_provider_error(&wrapped), reason);
            assert_eq!(
                crate::services::provider_chat::provider_error_class(&wrapped),
                class
            );
            assert!(!wrapped.is_retryable());
        }
    }

    #[test]
    fn response_stopped_event_names_the_message_and_the_reason() {
        let data = response_stopped_event_data(Uuid::from_u128(5), StopReason::UserCancelled);
        let value: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(value["message_id"], Uuid::from_u128(5).to_string());
        assert_eq!(value["stop_reason"], "user_cancelled");
    }

    #[test]
    fn whitelisted_model_is_allowed() {
        assert!(is_model_whitelisted(&whitelist(&["gpt-4o"]), &["gpt-4o"]));
    }

    #[test]
    fn model_missing_from_whitelist_is_rejected() {
        assert!(!is_model_whitelisted(
            &whitelist(&["gpt-4o"]),
            &["gpt-4o-mini"]
        ));
    }

    #[test]
    fn empty_whitelist_rejects_every_model() {
        assert!(!is_model_whitelisted(&[], &["gpt-4o"]));
    }

    #[test]
    fn whitelist_match_is_case_sensitive_like_the_models_listing() {
        assert!(!is_model_whitelisted(&whitelist(&["gpt-4o"]), &["GPT-4o"]));
    }

    #[test]
    fn empty_identifier_never_matches_an_empty_whitelist_entry() {
        assert!(!is_model_whitelisted(&whitelist(&[""]), &[""]));
    }

    #[test]
    fn model_whitelisted_by_display_name_is_allowed_by_key() {
        let resolved = model("openai", "gpt-4o-2024", "GPT-4o");
        let identifiers = model_identifiers("gpt-4o-2024", "openai", Some(&resolved), None);

        assert!(is_model_whitelisted(&whitelist(&["GPT-4o"]), &identifiers));
    }

    #[test]
    fn catalog_model_from_another_engine_does_not_widen_the_whitelist() {
        let other_engine = model("azure", "shared-key", "Whitelisted Elsewhere");
        let identifiers = model_identifiers("shared-key", "openai", None, Some(&other_engine));

        assert_eq!(identifiers, vec!["shared-key"]);
        assert!(!is_model_whitelisted(
            &whitelist(&["Whitelisted Elsewhere"]),
            &identifiers
        ));
    }

    #[test]
    fn engine_comparison_ignores_case() {
        let resolved = model("OpenAI", "gpt-4o", "GPT-4o");
        let identifiers = model_identifiers("gpt-4o", "openai", None, Some(&resolved));

        assert_eq!(identifiers, vec!["gpt-4o", "gpt-4o", "GPT-4o"]);
    }

    #[test]
    fn department_without_budget_is_unlimited_even_with_block_action() {
        assert_eq!(
            department_budget_gate(Decimal::ZERO, Decimal::ZERO, &ActionOnExceed::Block),
            DepartmentBudgetGate::Open
        );
    }

    #[test]
    fn department_without_budget_gets_no_warning() {
        assert_eq!(
            department_budget_gate(Decimal::ZERO, Decimal::ZERO, &ActionOnExceed::Warn),
            DepartmentBudgetGate::Open
        );
    }

    #[test]
    fn negative_allocation_is_treated_as_no_budget() {
        assert_eq!(
            department_budget_gate(Decimal::NEGATIVE_ONE, Decimal::ZERO, &ActionOnExceed::Block),
            DepartmentBudgetGate::Open
        );
    }

    #[test]
    fn department_with_remaining_budget_is_open() {
        assert_eq!(
            department_budget_gate(
                Decimal::from(100),
                Decimal::new(1, 2),
                &ActionOnExceed::Block
            ),
            DepartmentBudgetGate::Open
        );
    }

    #[test]
    fn exhausted_budget_with_block_action_blocks() {
        assert_eq!(
            department_budget_gate(Decimal::from(100), Decimal::ZERO, &ActionOnExceed::Block),
            DepartmentBudgetGate::Block
        );
    }

    #[test]
    fn exhausted_budget_with_warn_action_warns() {
        assert_eq!(
            department_budget_gate(Decimal::from(100), Decimal::ZERO, &ActionOnExceed::Warn),
            DepartmentBudgetGate::Warn
        );
    }

    #[test]
    fn overspent_budget_counts_as_exhausted() {
        assert_eq!(
            department_budget_gate(
                Decimal::from(100),
                Decimal::NEGATIVE_ONE,
                &ActionOnExceed::Block
            ),
            DepartmentBudgetGate::Block
        );
    }

    #[test]
    fn tool_round_continues_with_results_when_not_cancelled() {
        assert_eq!(
            next_tool_round(false, false, true),
            ToolRoundOutcome::Continue
        );
    }

    #[test]
    fn cancel_during_tool_round_is_reported_instead_of_continuing() {
        assert_eq!(
            next_tool_round(true, false, true),
            ToolRoundOutcome::ReportCancel
        );
    }

    #[test]
    fn cancel_before_any_tool_ran_is_still_reported() {
        assert_eq!(
            next_tool_round(true, false, false),
            ToolRoundOutcome::ReportCancel
        );
    }

    #[test]
    fn cancel_wins_over_pending_oauth() {
        assert_eq!(
            next_tool_round(true, true, true),
            ToolRoundOutcome::ReportCancel
        );
    }

    #[test]
    fn oauth_prompt_finishes_the_tool_round() {
        assert_eq!(next_tool_round(false, true, true), ToolRoundOutcome::Finish);
    }

    #[test]
    fn tool_round_without_results_finishes() {
        assert_eq!(
            next_tool_round(false, false, false),
            ToolRoundOutcome::Finish
        );
    }

    #[tokio::test]
    async fn cancel_sent_while_nobody_waits_is_not_lost() {
        let handle = StreamCancel::new(Uuid::nil());
        handle.cancel(StopReason::UserCancelled);

        let result = tokio::time::timeout(Duration::from_millis(100), handle.cancelled()).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn waiting_stream_is_woken_by_cancel() {
        let handle = std::sync::Arc::new(StreamCancel::new(Uuid::nil()));
        let waiter = tokio::spawn({
            let handle = handle.clone();
            async move { handle.cancelled().await }
        });
        tokio::task::yield_now().await;
        handle.cancel(StopReason::UserCancelled);

        let result = tokio::time::timeout(Duration::from_secs(1), waiter).await;

        assert!(matches!(result, Ok(Ok(()))));
    }

    #[tokio::test]
    async fn uncancelled_stream_keeps_waiting() {
        let handle = StreamCancel::new(Uuid::nil());

        let result = tokio::time::timeout(Duration::from_millis(20), handle.cancelled()).await;

        assert!(result.is_err());
    }

    #[test]
    fn persistence_error_event_uses_db_timeout_code() {
        let payload: serde_json::Value =
            serde_json::from_str(&persistence_error_event_data()).expect("json payload");

        assert_eq!(payload["detail"]["type"], "rich");
        assert_eq!(payload["detail"]["code"], 5001);
    }

    #[test]
    fn first_content_chunk_is_saved_immediately() {
        let checkpoint = checkpoint();

        assert!(checkpoint.is_due(Instant::now()));
    }

    #[test]
    fn content_chunks_inside_the_interval_are_deferred() {
        let mut checkpoint = checkpoint();
        let start = Instant::now();
        checkpoint.saved(start);

        assert!(!checkpoint.is_due(start + Duration::from_millis(499)));
    }

    #[test]
    fn content_is_saved_again_once_the_interval_elapses() {
        let mut checkpoint = checkpoint();
        let start = Instant::now();
        checkpoint.saved(start);

        assert!(checkpoint.is_due(start + CONTENT_SAVE_INTERVAL));
    }

    #[test]
    fn deferred_content_keeps_only_the_latest_text() {
        let mut checkpoint = checkpoint();
        checkpoint.defer("Hel");
        checkpoint.defer("Hello");

        assert_eq!(checkpoint.unsaved.as_deref(), Some("Hello"));
    }

    #[test]
    fn a_save_clears_deferred_content() {
        let mut checkpoint = checkpoint();
        checkpoint.defer("Hello");
        checkpoint.saved(Instant::now());

        assert!(checkpoint.unsaved.is_none());
    }

    #[test]
    fn a_disconnect_is_a_network_error_unless_the_user_asked_to_stop() {
        assert_eq!(
            reason_when_dropped(Some(StopReason::NetworkError), None),
            Some(StopReason::NetworkError)
        );
        assert_eq!(
            reason_when_dropped(
                Some(StopReason::NetworkError),
                Some(StopReason::UserCancelled)
            ),
            Some(StopReason::UserCancelled)
        );
    }

    #[test]
    fn a_stop_request_never_replaces_a_recorded_failure_or_a_finished_reply() {
        assert_eq!(
            reason_when_dropped(
                Some(StopReason::ProviderError),
                Some(StopReason::UserCancelled)
            ),
            Some(StopReason::ProviderError)
        );
        assert_eq!(
            reason_when_dropped(None, Some(StopReason::UserCancelled)),
            None
        );
    }

    #[tokio::test]
    async fn a_stop_request_arriving_just_after_the_disconnect_is_still_seen() {
        let cancel = Arc::new(StreamCancel::new(Uuid::nil()));
        let stopper = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stopper.cancel(StopReason::UserCancelled);
        });

        let requested = stop_request_within(&cancel, Duration::from_secs(5)).await;

        assert_eq!(requested, Some(StopReason::UserCancelled));
    }

    #[tokio::test]
    async fn without_a_stop_request_the_grace_period_ends_empty() {
        let cancel = StreamCancel::new(Uuid::nil());
        assert_eq!(
            stop_request_within(&cancel, Duration::from_millis(20)).await,
            None
        );
    }

    #[tokio::test]
    async fn a_settled_reply_releases_its_cancel_handle() {
        let message_id = Uuid::new_v4();
        let cancel = Arc::new(StreamCancel::new(Uuid::nil()));
        let registry = StreamCancellations::default();
        registry.write().await.insert(message_id, cancel.clone());

        settle_reply(
            DatabaseConnection::Disconnected,
            message_id,
            None,
            None,
            cancel,
            registry.clone(),
            Duration::from_millis(20),
        )
        .await;

        assert!(registry.read().await.is_empty());
    }

    #[tokio::test]
    async fn a_dropped_stream_releases_its_cancel_handle() {
        let message_id = Uuid::new_v4();
        let cancel = Arc::new(StreamCancel::new(Uuid::nil()));
        let registry = StreamCancellations::default();
        registry.write().await.insert(message_id, cancel.clone());
        let mut checkpoint = ContentCheckpoint::new(
            DatabaseConnection::Disconnected,
            message_id,
            cancel.clone(),
            registry.clone(),
        );
        checkpoint.finish();

        drop(checkpoint);
        for _ in 0..100 {
            if registry.read().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        assert!(registry.read().await.is_empty());
    }

    #[test]
    fn dropping_with_unsaved_content_outside_a_runtime_does_not_panic() {
        let mut checkpoint = checkpoint();
        checkpoint.defer("Hello");

        drop(checkpoint);
    }
}
