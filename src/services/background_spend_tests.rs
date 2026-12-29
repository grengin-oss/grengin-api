// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

// Runs on the disposable security-test database: background model calls (extraction, summaries,
// embeddings) go through a fake provider that is neither "openai" nor "anthropic".

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use futures_util::stream;
use llm_plugin::{
    ChatCapabilities, ChatProvider, ChatRequest, ChatSession, EmbeddingProvider, EmbeddingRequest,
    EmbeddingResult, FinishReason, ModelId, ModelProvider, ProviderCapabilities,
    ProviderDescriptor, ProviderError, ProviderEvent, ProviderEventStream, ProviderId,
    ProviderModel, ProviderModelType, ProviderPlugin, TokenUsage, ToolCallId, ToolResult,
};
use rust_decimal::Decimal;
use sea_orm::{
    ColumnTrait, ConnectionTrait, Database, DatabaseConnection, EntityTrait, QueryFilter,
    QueryOrder,
};
use serde_json::json;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::{
    config::setting::{AuthSettings, EmbeddingSettings, RagSettings, ServerSettings, Settings},
    models::{
        conversation_summaries, messages::ChatRole, project_sources, usage_logs,
        usage_logs::UsageLogStatus,
    },
    services::{
        client_ip::TrustedProxies,
        file_storage::{FileWrite, StorageCategory, store_file_bytes},
        llm_usage_gate::{UsageCharge, UsagePurpose, UsageSubject},
        model_pricing::ModelPricing,
        project_source_processing::process_project_source,
        rag::{EmbeddingTarget, embed_messages, update_conversation_summary},
    },
    state::{AppState, SharedState},
};

const TEXT_MODEL: &str = "seer";
const EMBED_MODEL: &str = "etch";
const CHAT_INPUT_TOKENS: u32 = 100;
const CHAT_OUTPUT_TOKENS: u32 = 20;
const EMBED_TOKENS: u32 = 40;

fn chat_cost() -> Decimal {
    Decimal::from_str_exact("0.00036").unwrap()
}

fn embedding_cost() -> Decimal {
    Decimal::from_str_exact("0.00002").unwrap()
}

#[derive(Default)]
struct Calls {
    chat: AtomicUsize,
    embed: AtomicUsize,
    omit_usage: AtomicBool,
    omit_embedding_price: AtomicBool,
    invalid_embedding_price: AtomicBool,
    omit_text_price: AtomicBool,
    pause_chat: AtomicBool,
    empty_reply: AtomicBool,
    pause_embed: AtomicBool,
    embed_started: tokio::sync::Notify,
    embed_release: tokio::sync::Notify,
    chat_started: tokio::sync::Notify,
    chat_release: tokio::sync::Notify,
    chat_requests: std::sync::Mutex<Vec<String>>,
    tool_to_call: std::sync::Mutex<Option<String>>,
    listings: AtomicUsize,
    delete_key_after_lookup: std::sync::Mutex<Option<DatabaseConnection>>,
    tool_runs: AtomicUsize,
    continued: AtomicUsize,
}

struct FakeProvider {
    descriptor: ProviderDescriptor,
    calls: Arc<Calls>,
    text_model: String,
}

impl ProviderPlugin for FakeProvider {
    fn descriptor(&self) -> &ProviderDescriptor {
        &self.descriptor
    }

    fn chat(&self) -> Option<&dyn ChatProvider> {
        Some(self)
    }

    fn embeddings(&self) -> Option<&dyn EmbeddingProvider> {
        Some(self)
    }

    fn images(&self) -> Option<&dyn llm_plugin::ImageProvider> {
        None
    }

    // The first thing a caller does with a provider it looked up is ask what it can list.
    fn models(&self) -> Option<&dyn ModelProvider> {
        if let Some(db) = self.calls.delete_key_after_lookup.lock().unwrap().take() {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(db.execute_unprepared(&format!(
                    r#"UPDATE ai_engines SET "apiKey" = NULL, "isEnabled" = false WHERE "engineKey" = '{}'"#,
                    self.descriptor.id
                )))
            })
            .expect("key deleted");
        }
        Some(self)
    }
}

#[async_trait]
impl ChatProvider for FakeProvider {
    async fn start(&self, request: ChatRequest) -> Result<Box<dyn ChatSession>, ProviderError> {
        assert_eq!(request.model.as_str(), self.text_model);
        self.calls.chat.fetch_add(1, Ordering::SeqCst);
        self.calls
            .chat_requests
            .lock()
            .unwrap()
            .push(serde_json::to_string(&request.messages).unwrap());
        if self.calls.pause_chat.load(Ordering::SeqCst) {
            self.calls.chat_started.notify_one();
            self.calls.chat_release.notified().await;
        }
        Ok(Box::new(FakeSession {
            omit_usage: self.calls.omit_usage.load(Ordering::SeqCst),
            tool_to_call: (!request.tools.is_empty())
                .then(|| self.calls.tool_to_call.lock().unwrap().take())
                .flatten(),
            calls: self.calls.clone(),
        }))
    }
}

struct FakeSession {
    omit_usage: bool,
    tool_to_call: Option<String>,
    calls: Arc<Calls>,
}

#[async_trait]
impl ChatSession for FakeSession {
    async fn stream(&mut self) -> Result<ProviderEventStream, ProviderError> {
        if let Some(name) = self.tool_to_call.take() {
            let id = ToolCallId::new("call-1");
            return Ok(Box::pin(stream::iter([
                Ok(ProviderEvent::ToolCallStart {
                    id: id.clone(),
                    name,
                    index: 0,
                }),
                Ok(ProviderEvent::ToolCallEnd { id }),
                Ok(ProviderEvent::Completed {
                    finish_reason: Some(FinishReason::ToolCalls),
                }),
            ])));
        }
        let mut events = vec![
            Ok(ProviderEvent::TextDelta {
                text: "Fixture notes about quarterly budgets and owners.".to_string(),
            }),
            Ok(ProviderEvent::Usage {
                usage: TokenUsage {
                    input_tokens: Some(CHAT_INPUT_TOKENS),
                    output_tokens: Some(CHAT_OUTPUT_TOKENS),
                    ..Default::default()
                },
            }),
            Ok(ProviderEvent::Completed {
                finish_reason: None,
            }),
        ];
        if self.calls.empty_reply.load(Ordering::SeqCst) {
            drop(events.remove(0));
        }
        if self.omit_usage {
            events.retain(|event| !matches!(event, Ok(ProviderEvent::Usage { .. })));
        }
        Ok(Box::pin(stream::iter(events)))
    }

    async fn continue_with_tools(
        &mut self,
        _results: Vec<ToolResult>,
    ) -> Result<ProviderEventStream, ProviderError> {
        self.calls.continued.fetch_add(1, Ordering::SeqCst);
        self.stream().await
    }
}

#[async_trait]
impl EmbeddingProvider for FakeProvider {
    async fn embed(&self, request: EmbeddingRequest) -> Result<EmbeddingResult, ProviderError> {
        assert_eq!(request.model.as_str(), EMBED_MODEL);
        self.calls.embed.fetch_add(1, Ordering::SeqCst);
        if self.calls.pause_embed.load(Ordering::SeqCst) {
            self.calls.embed_started.notify_one();
            self.calls.embed_release.notified().await;
        }
        let dimensions = request.dimensions.unwrap_or(1536) as usize;
        Ok(EmbeddingResult {
            vectors: request
                .inputs
                .iter()
                .map(|_| vec![0.25; dimensions])
                .collect(),
            usage: Some(TokenUsage {
                input_tokens: Some(EMBED_TOKENS),
                ..Default::default()
            }),
        })
    }
}

#[async_trait]
impl ModelProvider for FakeProvider {
    async fn list_models(&self) -> Result<Vec<ProviderModel>, ProviderError> {
        self.calls.listings.fetch_add(1, Ordering::SeqCst);
        Ok(self.static_models())
    }

    fn static_models(&self) -> Vec<ProviderModel> {
        vec![
            ProviderModel {
                id: ModelId::new(self.text_model.clone()),
                name: "Seer".to_string(),
                model_type: ProviderModelType::TextGenerator,
                capabilities: ProviderCapabilities {
                    chat: Some(ChatCapabilities {
                        streaming: true,
                        vision: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                metadata: if self.calls.omit_text_price.load(Ordering::SeqCst) {
                    json!({"supportsPdfNative":true})
                } else {
                    json!({
                        "inputTokenRate": 2.0,
                        "outputTokenRate": 8.0,
                        "supportsPdfNative": true,
                    })
                },
            },
            ProviderModel {
                id: ModelId::new(EMBED_MODEL),
                name: "Etch".to_string(),
                model_type: ProviderModelType::TextEmbedder,
                capabilities: ProviderCapabilities::default(),
                metadata: if self.calls.omit_embedding_price.load(Ordering::SeqCst) {
                    json!({})
                } else if self.calls.invalid_embedding_price.load(Ordering::SeqCst) {
                    json!({"inputTokenRate":-1.0})
                } else {
                    json!({ "inputTokenRate": 0.5 })
                },
            },
        ]
    }
}

struct Owner {
    user: Uuid,
    department: Uuid,
    engine_key: String,
}

fn charges_for(ledger: &[usage_logs::Model], purpose: &str) -> Vec<usage_logs::Model> {
    ledger
        .iter()
        .filter(|row| {
            row.metadata
                .as_ref()
                .and_then(|metadata| metadata.get("purpose"))
                .and_then(|value| value.as_str())
                == Some(purpose)
        })
        .cloned()
        .collect()
}

fn assert_one_charge(rows: &[usage_logs::Model], owner: &Owner, model: &str, cost: Decimal) {
    assert_eq!(rows.len(), 1, "one charge per provider call: {rows:?}");
    let row = &rows[0];
    assert_eq!(row.user_id, owner.user);
    assert_eq!(row.department, Some(owner.department.to_string()));
    assert_eq!(row.model_provider, owner.engine_key);
    assert_eq!(row.model_name, model);
    assert_eq!(row.status, UsageLogStatus::Charged);
    assert_eq!(row.cost_usd, cost);
}

struct Fixture {
    db: DatabaseConnection,
    state: SharedState,
    calls: Arc<Calls>,
    engine_key: String,
    engine_id: Uuid,
    user: Uuid,
    department: Uuid,
    storage_root: PathBuf,
}

impl Fixture {
    // A blocked department's allocation (budgetAllocated keeps two decimals) is already spent by an
    // earlier chat reply.
    async fn new(blocked: bool) -> Self {
        Self::with_memory(blocked, true, 8000).await
    }

    async fn with_memory(
        blocked: bool,
        conversation_memory: bool,
        max_context_tokens: usize,
    ) -> Self {
        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let suffix = Uuid::new_v4().simple().to_string();
        let engine_key = format!("acme-{}", &suffix[..10]);
        let (engine_id, user, department) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let (allocated, action) = if blocked {
            ("1", "block")
        } else {
            ("100", "block")
        };
        db.execute_unprepared(&format!(
            r#"INSERT INTO departments (id, name, path, depth, "createdAt", "updatedAt", "budgetAllocated", "budgetPeriod", "actionOnExceed")
                 VALUES ('{department}', 'spend-{suffix}', 't{suffix}', 0, now(), now(), {allocated}, 'monthly', '{action}');
               INSERT INTO department_allowed_models (id, "departmentId", provider, model, "createdAt", "updatedAt")
                 VALUES ('{}', '{department}', '{engine_key}', '{TEXT_MODEL}', now(), now());
               INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt", "departmentId")
                 VALUES ('{user}', 'active', 'spend-{user}@example.invalid', true, false, now(), now(), now(), '{department}');
               INSERT INTO ai_engines (id, "displayName", "isEnabled", "engineKey", "apiKeyStatus", "whitelistModels", "defaultModel", "createdAt", "updatedAt")
                 VALUES ('{engine_id}', 'Acme fixture', true, '{engine_key}', 'not_configured', ARRAY['{TEXT_MODEL}'], '{TEXT_MODEL}', now(), now());"#,
            Uuid::new_v4()
        ))
        .await
        .expect("fixture rows");

        let storage_root = std::env::temp_dir().join(format!("grengin-spend-{suffix}"));
        let settings = Settings {
            auth: AuthSettings {
                jwt_secret: "test-only".to_string(),
                app_key: [7; 32],
                redirect_url: "http://127.0.0.1".to_string(),
                database_url: url,
                auto_migrate: false,
                bootstrap_super_admin_email: None,
            },
            server: ServerSettings {
                host: "127.0.0.1".to_string(),
                port: 0,
                trusted_proxies: TrustedProxies::from_setting(None).expect("loopback proxies"),
            },
            ai_engines_cache: RwLock::new(HashMap::new()),
            embedding: RwLock::new(Some(EmbeddingSettings {
                provider: engine_key.clone(),
                model: EMBED_MODEL.to_string(),
                dimensions: None,
                is_enabled: true,
            })),
            rag: RagSettings {
                enabled: conversation_memory,
                summary_enabled: true,
                retrieval_enabled: true,
                recent_message_pairs: 1,
                retrieval_top_k: 3,
                max_context_tokens,
                summary_llm_provider: None,
                summary_llm_model: None,
            },
            file_storage_root: storage_root.clone(),
            attachments: crate::config::setting::AttachmentSettings {
                accepted_types: vec!["*/*".into()],
                max_file_bytes: 25 * 1024 * 1024,
                max_files_per_message: crate::config::setting::MAX_ATTACHMENTS_PER_REQUEST,
            },
        };
        settings
            .set_ai_engine_cache(
                engine_key.clone(),
                None,
                true,
                vec![TEXT_MODEL.to_string(), EMBED_MODEL.to_string()],
            )
            .await;
        let state = AppState::for_tests(db.clone(), settings);
        let calls = Arc::new(Calls::default());
        state
            .provider_registry
            .register(Arc::new(FakeProvider {
                descriptor: ProviderDescriptor {
                    id: ProviderId::new(engine_key.clone()),
                    version: "1".to_string(),
                    name: "Acme".to_string(),
                    capabilities: ProviderCapabilities {
                        chat: Some(ChatCapabilities {
                            streaming: true,
                            vision: true,
                            ..Default::default()
                        }),
                        embeddings: true,
                        model_listing: true,
                        ..Default::default()
                    },
                },
                calls: calls.clone(),
                text_model: TEXT_MODEL.to_string(),
            }))
            .await;
        let fixture = Self {
            db,
            state,
            calls,
            engine_key,
            engine_id,
            user,
            department,
            storage_root,
        };
        if blocked {
            let conversation = fixture.conversation().await;
            fixture
                .message(conversation, ChatRole::Assistant, 0, "5")
                .await;
        }
        fixture
    }

    async fn register_with_tools(&self) {
        let mut descriptor = self
            .state
            .provider_registry
            .get_by_str(&self.engine_key)
            .await
            .expect("registered provider")
            .descriptor()
            .clone();
        if let Some(chat) = descriptor.capabilities.chat.as_mut() {
            chat.tools = true;
        }
        self.state
            .provider_registry
            .register(Arc::new(FakeProvider {
                descriptor,
                calls: self.calls.clone(),
                text_model: TEXT_MODEL.to_string(),
            }))
            .await;
    }

    async fn conversation(&self) -> Uuid {
        let id = Uuid::new_v4();
        self.db
            .execute_unprepared(&format!(
                r#"INSERT INTO conversations (id, "userId", "modelProvider", "modelName", "createdAt", "updatedAt", "messageCount", "totalTokens", "totalCost")
                     VALUES ('{id}', '{}', '{}', '{TEXT_MODEL}', now(), now(), 0, 0, 0)"#,
                self.user, self.engine_key
            ))
            .await
            .expect("conversation");
        id
    }

    async fn message(&self, conversation: Uuid, role: ChatRole, order: i64, cost: &str) -> Uuid {
        let id = Uuid::new_v4();
        let created_at = Utc::now() - Duration::minutes(10) + Duration::seconds(order);
        let role = match role {
            ChatRole::Assistant => "assistant",
            _ => "user",
        };
        self.db
            .execute_unprepared(&format!(
                r#"INSERT INTO messages (id, "conversationId", role, "messageContent", "modelProvider", "modelName", "requestTokens", "responseTokens", "toolsCalls", "toolsResults", "createdAt", "updatedAt", "totalTokens", latency, cost)
                     VALUES ('{id}', '{conversation}', '{role}', 'Message {order} about budgets', '{}', '{TEXT_MODEL}', 0, 0, '{{}}', '{{}}', '{}', '{}', 0, 0, {cost})"#,
                self.engine_key,
                created_at.to_rfc3339(),
                created_at.to_rfc3339()
            ))
            .await
            .expect("message");
        id
    }

    async fn ledger(&self) -> Vec<usage_logs::Model> {
        usage_logs::Entity::find()
            .filter(usage_logs::Column::UserId.eq(self.user))
            .order_by_asc(usage_logs::Column::Timestamp)
            .all(&self.db)
            .await
            .expect("ledger rows")
    }

    fn owner(&self) -> Owner {
        Owner {
            user: self.user,
            department: self.department,
            engine_key: self.engine_key.clone(),
        }
    }

    async fn project_source(&self) -> Uuid {
        let (project, source, file) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        self.db
            .execute_unprepared(&format!(
                r#"INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                     VALUES ('{project}', 'Spend fixture', 'general', 'private', '{}', now(), now())"#,
                self.user
            ))
            .await
            .expect("project");
        store_file_bytes(
            &self.db,
            &self.storage_root,
            self.user,
            FileWrite {
                id: file,
                category: StorageCategory::File,
                name: "scan.png",
                content_type: "image/png",
                bytes: b"\x89PNG\r\n\x1a\nfixture-image-bytes",
                content_sha256: None,
                description: None,
                metadata: None,
            },
        )
        .await
        .expect("stored image");
        self.db
            .execute_unprepared(&format!(
                r#"INSERT INTO project_sources (id, "projectId", "fileName", "fileType", "fileSize", origin, "uploadedAt", "fileId", "processingStatus")
                     VALUES ('{source}', '{project}', 'scan.png', 'image/png', 27, 'upload', now(), '{file}', 'pending')"#
            ))
            .await
            .expect("project source");
        process_project_source(self.state.clone(), self.user, source, project, file).await;
        source
    }

    async fn text_source(&self, project: Uuid, name: &str, text: &str, status: &str) -> Uuid {
        let (source, file) = (Uuid::new_v4(), Uuid::new_v4());
        store_file_bytes(
            &self.db,
            &self.storage_root,
            self.user,
            FileWrite {
                id: file,
                category: StorageCategory::File,
                name,
                content_type: "text/plain",
                bytes: text.as_bytes(),
                content_sha256: None,
                description: None,
                metadata: None,
            },
        )
        .await
        .expect("stored text");
        self.db
            .execute_unprepared(&format!(
                r#"INSERT INTO project_sources (id, "projectId", "fileName", "fileType", "fileSize", origin, "uploadedAt", "fileId", "processingStatus")
                     VALUES ('{source}', '{project}', '{name}', 'text/plain', {}, 'upload', now(), '{file}', '{status}')"#,
                text.len()
            ))
            .await
            .expect("project source");
        if status == "pending" {
            process_project_source(self.state.clone(), self.user, source, project, file).await;
        }
        source
    }

    async fn set_embeddings_enabled(&self, enabled: bool) {
        let mut config = self.state.settings.get_embedding_config().await.unwrap();
        config.is_enabled = enabled;
        self.state
            .settings
            .set_embedding_config_in_state(config)
            .await;
    }

    async fn source_status(&self, source: Uuid) -> project_sources::Model {
        project_sources::Entity::find_by_id(source)
            .one(&self.db)
            .await
            .expect("source query")
            .expect("source row")
    }

    async fn cleanup(self) {
        let user = self.user;
        self.db
            .execute_unprepared(&format!(
                r#"DELETE FROM project_source_chunks WHERE "projectId" IN (SELECT id FROM projects WHERE "ownerId" = '{user}');
                   DELETE FROM project_sources WHERE "projectId" IN (SELECT id FROM projects WHERE "ownerId" = '{user}');
                   DELETE FROM projects WHERE "ownerId" = '{user}';
                   DELETE FROM files WHERE "userId" = '{user}';
                   DELETE FROM message_embeddings WHERE "conversationId" IN (SELECT id FROM conversations WHERE "userId" = '{user}');
                   DELETE FROM conversation_summaries WHERE "conversationId" IN (SELECT id FROM conversations WHERE "userId" = '{user}');
                   UPDATE messages SET "previousMessageId" = NULL WHERE "conversationId" IN (SELECT id FROM conversations WHERE "userId" = '{user}');
                   DELETE FROM messages WHERE "conversationId" IN (SELECT id FROM conversations WHERE "userId" = '{user}');
                   DELETE FROM conversations WHERE "userId" = '{user}';
                   DELETE FROM notifications WHERE "departmentId" = '{}';
                   DELETE FROM users WHERE id = '{user}';
                   DELETE FROM department_allowed_models WHERE "departmentId" = '{}';
                   DELETE FROM departments WHERE id = '{}';
                   DELETE FROM ai_engines WHERE id = '{}';"#,
                self.department, self.department, self.department, self.engine_id
            ))
            .await
            .expect("cleanup");
        let _ = tokio::fs::remove_dir_all(&self.storage_root).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn source_extraction_and_its_embedding_each_write_one_charge() {
    let fixture = Fixture::new(false).await;
    let owner = fixture.owner();
    let source = fixture.project_source().await;

    let status = fixture.source_status(source).await;
    let ledger = fixture.ledger().await;
    let calls = (
        fixture.calls.chat.load(Ordering::SeqCst),
        fixture.calls.embed.load(Ordering::SeqCst),
    );
    fixture.cleanup().await;
    assert_eq!(
        status.processing_status, "ready",
        "{:?}",
        status.processing_error
    );
    assert_eq!(calls, (1, 1));
    assert_eq!(ledger.len(), 2, "one charge per provider call");
    let extraction = charges_for(&ledger, "source_extraction");
    assert_one_charge(&extraction, &owner, TEXT_MODEL, chat_cost());
    assert_eq!(extraction[0].request_tokens, i64::from(CHAT_INPUT_TOKENS));
    assert_eq!(extraction[0].response_tokens, i64::from(CHAT_OUTPUT_TOKENS));
    assert_eq!(extraction[0].conversation_id, None);
    let embedding = charges_for(&ledger, "source_embedding");
    assert_one_charge(&embedding, &owner, EMBED_MODEL, embedding_cost());
    assert_eq!(embedding[0].request_tokens, i64::from(EMBED_TOKENS));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_text_file_is_read_on_the_first_turn_without_embeddings() {
    let fixture = Fixture::with_memory(false, false, 8000).await;
    fixture.set_embeddings_enabled(false).await;
    let project = Uuid::new_v4();
    let (stranger, stranger_project) = (Uuid::new_v4(), Uuid::new_v4());
    fixture
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                 VALUES ('{project}', 'Notes', 'general', 'private', '{}', now(), now());
               INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt", "departmentId")
                 VALUES ('{stranger}', 'active', 'stranger-{stranger}@example.invalid', true, false, now(), now(), now(), '{}');
               INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                 VALUES ('{stranger_project}', 'Not yours', 'general', 'private', '{stranger}', now(), now())"#,
            fixture.user, fixture.department
        ))
        .await
        .expect("projects");
    let source = fixture
        .text_source(
            project,
            "owners.txt",
            "The budget owner is Ana Ruiz; cost code ZX-41.",
            "pending",
        )
        .await;
    let status = fixture.source_status(source).await;

    let first = chat_in_project(&fixture, project, None).await;
    let requests = fixture.calls.chat_requests.lock().unwrap().clone();
    let embeds = fixture.calls.embed.load(Ordering::SeqCst);
    let denied = crate::handlers::chat_stream::handle_chat_stream(
        crate::auth::claims::Claims {
            sub: "spend@example.invalid".into(),
            name: None,
            user_id: fixture.user,
            exp: usize::MAX,
        },
        None,
        axum::extract::State(fixture.state.clone()),
        None,
        axum::Json(
            serde_json::from_value(json!({
                "provider": fixture.engine_key,
                "model_name": TEXT_MODEL,
                "project_id": stranger_project,
                "messages": [{ "role": "user", "content": "Who owns the budget?", "files": [] }]
            }))
            .unwrap(),
        ),
    )
    .await
    .err();
    let conversations = user_conversations(&fixture).await.len();
    fixture
        .db
        .execute_unprepared(&format!(
            r#"DELETE FROM projects WHERE id = '{stranger_project}'; DELETE FROM users WHERE id = '{stranger}'"#
        ))
        .await
        .expect("stranger cleanup");
    fixture.cleanup().await;
    assert_eq!(
        status.processing_status, "ready",
        "{:?}",
        status.processing_error
    );
    assert!(first);
    assert!(
        requests
            .iter()
            .any(|request| request.contains("owners.txt (readable)") && request.contains("ZX-41")),
        "the first answer must see the file: {requests:?}"
    );
    assert_eq!(embeds, 0, "no embedding call without an embedding model");
    assert!(
        matches!(denied, Some(crate::error::AppError::ResourceNotFound)),
        "{denied:?}"
    );
    assert_eq!(conversations, 1, "a denied request creates no chat");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn files_saved_without_embeddings_become_searchable_once_enabled() {
    let fixture = Fixture::with_memory(false, false, 8000).await;
    fixture.set_embeddings_enabled(false).await;
    let project = Uuid::new_v4();
    fixture
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                 VALUES ('{project}', 'Notes', 'general', 'private', '{}', now(), now())"#,
            fixture.user
        ))
        .await
        .expect("project");
    let saved_while_off = fixture
        .text_source(project, "owners.txt", "Ana Ruiz owns ZX-41.", "pending")
        .await;
    // A pre-1.0.3 source marked ready with no text stays unread: no automatic re-read.
    let legacy = fixture
        .text_source(project, "legacy.txt", "Legacy note about ZX-42.", "ready")
        .await;
    let embeds_while_off = fixture.calls.embed.load(Ordering::SeqCst);

    fixture.set_embeddings_enabled(true).await;
    crate::services::project_source_processing::embed_pending_project_sources(&fixture.state).await;
    let chunks = {
        use crate::models::project_source_chunks::{Column, Entity};
        use sea_orm::{QuerySelect, sea_query::Expr};
        Entity::find()
            .filter(Column::ProjectId.eq(project))
            .select_only()
            .column(Column::ProjectSourceId)
            .column_as(
                Expr::col(Column::Embedding)
                    .is_not_null()
                    .and(Expr::col(Column::Provider).is_not_null())
                    .and(Expr::col(Column::Model).is_not_null()),
                "embedded",
            )
            .into_tuple::<(Uuid, bool)>()
            .all(&fixture.db)
            .await
            .expect("chunks")
    };
    let ledger = fixture.ledger().await;
    let owner = fixture.owner();
    fixture.cleanup().await;
    assert_eq!(embeds_while_off, 0);
    assert!(
        chunks
            .iter()
            .any(|(chunk_source, _)| *chunk_source == saved_while_off),
        "the file saved while embeddings were off is embedded"
    );
    assert!(
        chunks
            .iter()
            .all(|(chunk_source, _)| *chunk_source != legacy),
        "legacy sources are not re-read automatically"
    );
    assert!(chunks.iter().all(|(_, embedded)| *embedded));
    let charges = charges_for(&ledger, "source_embedding");
    assert_eq!(
        charges.len(),
        1,
        "one embedding charge for the one stored source"
    );
    assert!(charges.iter().all(|charge| charge.user_id == owner.user));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn the_backfill_passes_over_files_it_cannot_embed_and_runs_once_at_a_time() {
    let fixture = Fixture::with_memory(false, false, 8000).await;
    fixture.set_embeddings_enabled(false).await;
    let (project, blocked_project, blocked_owner) =
        (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    fixture
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                 VALUES ('{blocked_owner}', 'suspended', 'blocked-{blocked_owner}@example.invalid', true, false, now(), now(), now());
               INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                 VALUES ('{project}', 'Notes', 'general', 'private', '{}', now(), now()),
                        ('{blocked_project}', 'Blocked', 'general', 'private', '{blocked_owner}', now(), now())"#,
            fixture.user
        ))
        .await
        .expect("projects");
    for index in 0..6 {
        for project in [project, blocked_project] {
            fixture
                .text_source(project, &format!("{index}.txt"), "A short note.", "pending")
                .await;
        }
    }
    fixture.set_embeddings_enabled(true).await;
    tokio::join!(
        crate::services::project_source_processing::embed_pending_project_sources(&fixture.state),
        crate::services::project_source_processing::embed_pending_project_sources(&fixture.state),
    );
    let charges = charges_for(&fixture.ledger().await, "source_embedding");
    fixture
        .db
        .execute_unprepared(&format!(
            r#"DELETE FROM project_source_chunks WHERE "projectId" = '{blocked_project}';
               DELETE FROM project_sources WHERE "projectId" = '{blocked_project}';
               DELETE FROM projects WHERE id = '{blocked_project}';
               DELETE FROM users WHERE id = '{blocked_owner}'"#
        ))
        .await
        .expect("blocked owner cleanup");
    fixture.cleanup().await;
    assert_eq!(charges.len(), 6, "every file that can be embedded, once");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_backfill_during_an_upload_does_not_embed_the_same_file_again() {
    let fixture = Fixture::with_memory(false, false, 8000).await;
    let project = Uuid::new_v4();
    fixture
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                 VALUES ('{project}', 'Overlap', 'general', 'private', '{}', now(), now())"#,
            fixture.user
        ))
        .await
        .expect("project");
    fixture.calls.pause_embed.store(true, Ordering::SeqCst);
    let state = fixture.state.clone();
    let backfill = async {
        // The upload has sent its text to the provider and has not saved the result yet.
        fixture.calls.embed_started.notified().await;
        fixture.calls.pause_embed.store(false, Ordering::SeqCst);
        let run = tokio::spawn(async move {
            crate::services::project_source_processing::embed_pending_project_sources(&state).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!run.is_finished(), "the backfill waits for the upload");
        fixture.calls.embed_release.notify_one();
        run.await.expect("backfill");
    };
    tokio::join!(
        fixture.text_source(project, "note.txt", "A short note.", "pending"),
        backfill,
    );
    let calls = fixture.calls.embed.load(Ordering::SeqCst);
    let charges = charges_for(&fixture.ledger().await, "source_embedding");
    fixture.cleanup().await;
    assert_eq!((calls, charges.len()), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn very_long_files_are_stored_whole_and_embedded_in_batches() {
    use crate::models::project_source_chunks::{Column, Entity};
    use sea_orm::QuerySelect;
    let fixture = Fixture::with_memory(false, false, 8000).await;
    let project = Uuid::new_v4();
    fixture
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                 VALUES ('{project}', 'Long', 'general', 'private', '{}', now(), now())"#,
            fixture.user
        ))
        .await
        .expect("project");
    // Each chunk after the first adds 1,050 characters.
    let batched = fixture
        .text_source(project, "batched.txt", &"a".repeat(1050 * 250), "pending")
        .await;
    let embed_calls = fixture.calls.embed.load(Ordering::SeqCst);
    fixture.set_embeddings_enabled(false).await;
    let long = fixture
        .text_source(project, "long.txt", &"a".repeat(1050 * 11_000), "pending")
        .await;
    let status = fixture.source_status(long).await;
    let mut indexes = Vec::new();
    for source in [batched, long] {
        indexes.push(
            Entity::find()
                .filter(Column::ProjectSourceId.eq(source))
                .order_by_asc(Column::ChunkIndex)
                .select_only()
                .column(Column::ChunkIndex)
                .into_tuple::<i32>()
                .all(&fixture.db)
                .await
                .expect("chunks"),
        );
    }
    fixture.cleanup().await;
    assert_eq!(
        status.processing_status, "ready",
        "{:?}",
        status.processing_error
    );
    assert_eq!(embed_calls, 3);
    assert_eq!(indexes[0], (0..250).collect::<Vec<_>>());
    assert_eq!(indexes[1], (0..11_000).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_deleted_files_text_leaves_project_chats() {
    for embeddings in [false, true] {
        let fixture = Fixture::with_memory(false, false, 8000).await;
        fixture.set_embeddings_enabled(embeddings).await;
        let project = Uuid::new_v4();
        fixture
            .db
            .execute_unprepared(&format!(
                r#"INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                     VALUES ('{project}', 'Notes', 'general', 'private', '{}', now(), now())"#,
                fixture.user
            ))
            .await
            .expect("project");
        let removed = fixture
            .text_source(project, "owners.txt", "Ana Ruiz owns ZX-41.", "pending")
            .await;
        fixture
            .text_source(project, "rules.txt", "Budgets close on KEEP-7.", "pending")
            .await;
        chat_in_project(&fixture, project, None).await;
        let before = project_requests(&fixture);
        let conversation = user_conversations(&fixture).await[0].id;

        delete_source_file(&fixture, removed).await;
        let embeds = fixture.calls.embed.load(Ordering::SeqCst);
        if !embeddings {
            fixture.set_embeddings_enabled(true).await;
            crate::services::project_source_processing::embed_pending_project_sources(
                &fixture.state,
            )
            .await;
        }
        let backfilled = fixture.calls.embed.load(Ordering::SeqCst) - embeds;
        fixture.set_embeddings_enabled(embeddings).await;
        chat_in_project(&fixture, project, None).await;
        chat_in_project(&fixture, project, Some(conversation)).await;
        let after = project_requests(&fixture);
        fixture.cleanup().await;
        assert!(before.iter().all(|request| request.contains("ZX-41")));
        assert_eq!((before.len(), after.len()), (1, 2));
        for request in &after {
            assert!(!request.contains("ZX-41"), "{embeddings}: {request}");
            assert!(request.contains("KEEP-7"), "{embeddings}: {request}");
            assert!(request.contains("owners.txt (no text stored"), "{request}");
        }
        assert_eq!(
            backfilled,
            usize::from(!embeddings),
            "only the remaining file is sent to the embedding model"
        );
    }
}

// What happens to a file while a job that would send its text is waiting.
#[derive(Clone, Copy, Debug)]
enum WhileWaiting {
    Nothing,
    Deleted,
    Replaced,
}

impl WhileWaiting {
    async fn happen(self, fixture: &Fixture, source: Uuid) {
        match self {
            Self::Nothing => {}
            Self::Deleted => delete_source_file(fixture, source).await,
            Self::Replaced => {
                let mut edit: project_sources::ActiveModel =
                    fixture.source_status(source).await.into();
                let other = fixture
                    .text_source(
                        edit.project_id.clone().unwrap(),
                        "new.txt",
                        "New text.",
                        "ready",
                    )
                    .await;
                edit.file_id =
                    sea_orm::ActiveValue::Set(fixture.source_status(other).await.file_id);
                crate::services::project_source_processing::save_artifact_edit(&fixture.db, edit)
                    .await
                    .expect("edit");
            }
        }
    }
}

async fn delete_source_file(fixture: &Fixture, source: Uuid) {
    let file = fixture.source_status(source).await.file_id.unwrap();
    crate::handlers::file::delete_file_by_id(
        claims(fixture.user),
        axum::extract::Path(file),
        axum::extract::State(fixture.state.clone()),
    )
    .await
    .expect("file deleted");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_file_deleted_or_replaced_while_its_job_waits_is_not_sent() {
    for (change, when_queued, between_batches) in [
        (WhileWaiting::Nothing, 3, 3),
        (WhileWaiting::Deleted, 0, 1),
        (WhileWaiting::Replaced, 0, 1),
    ] {
        let fixture = Fixture::with_memory(false, false, 8000).await;
        fixture.set_embeddings_enabled(false).await;
        let project = Uuid::new_v4();
        fixture
            .db
            .execute_unprepared(&format!(
                r#"INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                     VALUES ('{project}', 'Queue', 'general', 'private', '{}', now(), now())"#,
                fixture.user
            ))
            .await
            .expect("project");
        // 250 chunks: three embedding requests.
        let text = "a".repeat(1050 * 250);
        let queued = fixture
            .text_source(project, "queued.txt", &text, "pending")
            .await;
        fixture.set_embeddings_enabled(true).await;
        let backfill = || {
            let state = fixture.state.clone();
            tokio::spawn(async move {
                crate::services::project_source_processing::embed_pending_project_sources(&state)
                    .await
            })
        };
        let lock = fixture.state.source_embedding_locks.lock(queued).await;
        let run = backfill();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!run.is_finished(), "the backfill waits for the source");
        change.happen(&fixture, queued).await;
        drop(lock);
        run.await.expect("backfill");
        let sent_when_queued = fixture.calls.embed.swap(0, Ordering::SeqCst);

        fixture.set_embeddings_enabled(false).await;
        let sending = fixture
            .text_source(project, "sending.txt", &text, "pending")
            .await;
        fixture.set_embeddings_enabled(true).await;
        fixture.calls.pause_embed.store(true, Ordering::SeqCst);
        let run = backfill();
        fixture.calls.embed_started.notified().await;
        fixture.calls.pause_embed.store(false, Ordering::SeqCst);
        change.happen(&fixture, sending).await;
        fixture.calls.embed_release.notify_one();
        run.await.expect("backfill");
        let sent_between_batches = fixture.calls.embed.load(Ordering::SeqCst);
        fixture.cleanup().await;
        assert_eq!(sent_when_queued, when_queued, "{change:?}");
        assert_eq!(sent_between_batches, between_batches, "{change:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_deleted_file_is_not_sent_for_reading() {
    let fixture = Fixture::new(false).await;
    let source = fixture.project_source().await;
    let row = fixture.source_status(source).await;
    let sent = fixture.calls.chat.load(Ordering::SeqCst);
    delete_source_file(&fixture, source).await;
    process_project_source(
        fixture.state.clone(),
        fixture.user,
        source,
        row.project_id,
        row.file_id.unwrap(),
    )
    .await;
    let status = fixture.source_status(source).await;
    let sent_after = fixture.calls.chat.load(Ordering::SeqCst);
    fixture.cleanup().await;
    assert_eq!((sent, sent_after), (1, 1));
    assert_eq!(status.processing_status, "error");
    assert_eq!(
        status.processing_error.as_deref(),
        Some("This file was deleted.")
    );
}

// Chat requests that carry the project's file list, leaving out the title call.
fn project_requests(fixture: &Fixture) -> Vec<String> {
    let mut requests = fixture.calls.chat_requests.lock().unwrap();
    std::mem::take(&mut *requests)
        .into_iter()
        .filter(|request| request.contains("Files in this project"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_slow_indexing_job_leaves_a_newer_artifact_edit_alone() {
    use crate::models::project_source_chunks::{Column, Entity};
    use sea_orm::QuerySelect;
    for old_job_fails in [false, true] {
        let fixture = Fixture::new(false).await;
        fixture.calls.pause_chat.store(true, Ordering::SeqCst);
        let edit = async {
            // The first job has sent its file for reading and has no text yet.
            fixture.calls.chat_started.notified().await;
            fixture.calls.pause_chat.store(false, Ordering::SeqCst);
            let source = project_sources::Entity::find()
                .inner_join(crate::models::projects::Entity)
                .filter(crate::models::projects::Column::OwnerId.eq(fixture.user))
                .one(&fixture.db)
                .await
                .expect("source query")
                .expect("source row");
            fixture
                .db
                .execute_unprepared(&format!(
                    r#"UPDATE project_sources SET origin = 'artifact' WHERE id = '{}'"#,
                    source.id
                ))
                .await
                .expect("artifact");
            let (_, axum::Json(edited)) = crate::handlers::projects::update_project_artifact(
                claims(fixture.user),
                axum::extract::State(fixture.state.clone()),
                axum::extract::Path((source.project_id, source.id)),
                axum::Json(
                    serde_json::from_value(json!({
                        "content": "Second revision.", "content_type": "text/markdown"
                    }))
                    .unwrap(),
                ),
            )
            .await
            .expect("edit");
            if old_job_fails {
                fixture.calls.empty_reply.store(true, Ordering::SeqCst);
            }
            fixture.calls.chat_release.notify_one();
            edited
        };
        let (source, edited) = tokio::join!(fixture.project_source(), edit);
        let current = fixture.source_status(source).await;
        let stored = Entity::find()
            .filter(Column::ProjectSourceId.eq(source))
            .select_only()
            .column(Column::Content)
            .into_tuple::<String>()
            .all(&fixture.db)
            .await
            .expect("chunks");
        fixture.cleanup().await;
        assert_eq!(current.file_id, edited.file_id);
        assert_eq!(
            stored,
            ["Second revision."],
            "old job fails: {old_job_fails}"
        );
        assert_eq!(
            (current.processing_status.as_str(), current.processing_error),
            ("ready", None),
            "old job fails: {old_job_fails}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_blocked_department_cannot_extract_sources() {
    let fixture = Fixture::new(true).await;
    let before = fixture.ledger().await.len();
    let source = fixture.project_source().await;

    let status = fixture.source_status(source).await;
    let after = fixture.ledger().await.len();
    let calls = (
        fixture.calls.chat.load(Ordering::SeqCst),
        fixture.calls.embed.load(Ordering::SeqCst),
    );
    fixture.cleanup().await;
    assert_eq!(before, 1, "the earlier reply's spend");
    assert_eq!(status.processing_status, "error");
    assert!(
        status
            .processing_error
            .as_deref()
            .is_some_and(|error| error.contains("DepartmentBudgetExceeded")),
        "{:?}",
        status.processing_error
    );
    assert_eq!(calls, (0, 0), "no provider call once the budget blocks");
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn summaries_and_message_embeddings_are_charged_once_beside_message_spend() {
    let fixture = Fixture::new(false).await;
    let conversation = fixture.conversation().await;
    let mut targets = Vec::new();
    for (order, role, cost) in [
        (0, ChatRole::User, "0"),
        (1, ChatRole::Assistant, "0.01"),
        (2, ChatRole::User, "0"),
        (3, ChatRole::Assistant, "0"),
    ] {
        let message_id = fixture.message(conversation, role, order, cost).await;
        targets.push(EmbeddingTarget {
            message_id,
            conversation_id: conversation,
            role,
            content: format!("Message {order} about budgets"),
            created_at: Utc::now(),
        });
    }

    let summary = update_conversation_summary(
        &fixture.state,
        fixture.user,
        conversation,
        &fixture.engine_key,
        TEXT_MODEL,
    )
    .await;
    let embedded = embed_messages(&fixture.state, fixture.user, targets).await;

    let owner = fixture.owner();
    let ledger = fixture.ledger().await;
    let summary_row = conversation_summaries::Entity::find()
        .filter(conversation_summaries::Column::ConversationId.eq(conversation))
        .one(&fixture.db)
        .await
        .expect("summary query");
    let calls = (
        fixture.calls.chat.load(Ordering::SeqCst),
        fixture.calls.embed.load(Ordering::SeqCst),
    );
    fixture.cleanup().await;
    assert!(summary.is_ok(), "{summary:?}");
    assert!(embedded.is_ok(), "{embedded:?}");
    assert!(summary_row.is_some(), "the summary must be written");
    assert_eq!(calls, (1, 1));
    let message_rows = ledger
        .iter()
        .filter(|row| {
            row.metadata
                .as_ref()
                .is_some_and(|metadata| metadata.get("messageId").is_some())
        })
        .count();
    assert_eq!(message_rows, 1, "message spend stays with the trigger");
    assert_eq!(ledger.len(), 3);
    let summaries = charges_for(&ledger, "conversation_summary");
    assert_one_charge(&summaries, &owner, TEXT_MODEL, chat_cost());
    assert_eq!(summaries[0].conversation_id, Some(conversation));
    let embeddings = charges_for(&ledger, "message_embedding");
    assert_one_charge(&embeddings, &owner, EMBED_MODEL, embedding_cost());
    assert_eq!(embeddings[0].conversation_id, Some(conversation));
    let total: Decimal = ledger.iter().map(|row| row.cost_usd).sum();
    assert_eq!(
        total,
        Decimal::from_str_exact("0.01").unwrap() + chat_cost() + embedding_cost()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_blocked_department_skips_summaries_and_embeddings_quietly() {
    let fixture = Fixture::new(true).await;
    let conversation = fixture.conversation().await;
    let mut targets = Vec::new();
    for order in 0..4 {
        let role = if order % 2 == 0 {
            ChatRole::User
        } else {
            ChatRole::Assistant
        };
        let message_id = fixture.message(conversation, role, order, "0").await;
        targets.push(EmbeddingTarget {
            message_id,
            conversation_id: conversation,
            role,
            content: format!("Message {order} about budgets"),
            created_at: Utc::now(),
        });
    }
    let before = fixture.ledger().await.len();

    let summary = update_conversation_summary(
        &fixture.state,
        fixture.user,
        conversation,
        &fixture.engine_key,
        TEXT_MODEL,
    )
    .await;
    let embedded = embed_messages(&fixture.state, fixture.user, targets).await;

    let after = fixture.ledger().await.len();
    let summary_row = conversation_summaries::Entity::find()
        .filter(conversation_summaries::Column::ConversationId.eq(conversation))
        .one(&fixture.db)
        .await
        .expect("summary query");
    let calls = (
        fixture.calls.chat.load(Ordering::SeqCst),
        fixture.calls.embed.load(Ordering::SeqCst),
    );
    fixture.cleanup().await;
    assert!(
        summary.is_ok(),
        "a refused summary is skipped, not an error"
    );
    assert!(
        embedded.is_ok(),
        "a refused embedding is skipped, not an error"
    );
    assert!(summary_row.is_none());
    assert_eq!(calls, (0, 0));
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn an_extraction_without_reported_usage_is_charged_an_estimate_not_zero() {
    let fixture = Fixture::new(false).await;
    fixture.calls.omit_usage.store(true, Ordering::SeqCst);
    let source = fixture.project_source().await;

    let status = fixture.source_status(source).await;
    let ledger = fixture.ledger().await;
    let calls = fixture.calls.chat.load(Ordering::SeqCst);
    fixture.cleanup().await;
    assert_eq!(
        status.processing_status, "ready",
        "{:?}",
        status.processing_error
    );
    assert_eq!(calls, 1);
    let extraction = charges_for(&ledger, "source_extraction");
    assert_eq!(extraction.len(), 1);
    assert!(
        extraction[0].cost_usd > Decimal::ZERO,
        "{:?}",
        extraction[0]
    );
    assert!(
        extraction[0].request_tokens >= 1_600,
        "the image is estimated"
    );
    assert!(extraction[0].response_tokens > 0, "the reply is estimated");
    assert_eq!(
        extraction[0]
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("estimatedTokens")),
        Some(&json!(true))
    );
}

fn summary_charge(fixture: &Fixture, user: Uuid, conversation: Option<Uuid>) -> UsageCharge {
    UsageCharge::pre_authorized(
        UsageSubject {
            user_id: user,
            purpose: UsagePurpose::ConversationSummary,
            conversation_id: conversation,
        },
        Some(fixture.department),
        &fixture.engine_key,
        TEXT_MODEL,
        ModelPricing::flat(Some(2.0), Some(8.0)),
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn deleting_the_conversation_first_does_not_lose_its_charge() {
    let fixture = Fixture::new(false).await;
    let conversation = fixture.conversation().await;
    let charge = summary_charge(&fixture, fixture.user, Some(conversation));
    fixture
        .db
        .execute_unprepared(&format!(
            "DELETE FROM conversations WHERE id = '{conversation}'"
        ))
        .await
        .expect("delete conversation");

    let recorded = charge
        .record(
            &fixture.state,
            crate::services::llm_usage_gate::TokenCounts::reported(100, 20),
        )
        .await;
    let ledger = fixture.ledger().await;
    fixture.cleanup().await;
    assert!(recorded.is_ok(), "{recorded:?}");
    assert_eq!(ledger.len(), 1, "the charge must survive the deletion");
    assert_eq!(ledger[0].conversation_id, None);
    assert_eq!(ledger[0].cost_usd, chat_cost());
    assert_eq!(
        ledger[0]
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("conversationId")),
        Some(&json!(conversation))
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn recording_one_charge_twice_writes_one_row() {
    let fixture = Fixture::new(false).await;
    let conversation = fixture.conversation().await;
    let charge = summary_charge(&fixture, fixture.user, Some(conversation));
    let tokens = crate::services::llm_usage_gate::TokenCounts::reported(100, 20);

    let first = charge.record(&fixture.state, tokens).await;
    let second = charge.record(&fixture.state, tokens).await;
    let ledger = fixture.ledger().await;
    fixture.cleanup().await;
    assert!(first.is_ok() && second.is_ok(), "{first:?} {second:?}");
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].conversation_id, Some(conversation));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_charge_that_cannot_be_written_is_reported_to_the_caller() {
    let fixture = Fixture::new(false).await;
    let missing_user = Uuid::new_v4();
    let charge = summary_charge(&fixture, missing_user, None);

    let recorded = charge
        .record(
            &fixture.state,
            crate::services::llm_usage_gate::TokenCounts::reported(100, 20),
        )
        .await;
    let rows = usage_logs::Entity::find()
        .filter(usage_logs::Column::UserId.eq(missing_user))
        .all(&fixture.db)
        .await
        .expect("ledger rows")
        .len();
    fixture.cleanup().await;
    assert!(
        matches!(recorded, Err(crate::error::AppError::DbTimeout)),
        "{recorded:?}"
    );
    assert_eq!(rows, 0);
}

// The first insert commits, then the caller is told the connection dropped, as when a commit's
// acknowledgement is lost. Retrying must not charge twice.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_committed_write_whose_acknowledgement_is_lost_is_not_charged_twice() {
    use sea_orm::{DbErr, RuntimeErr};
    let fixture = Fixture::new(false).await;
    let conversation = fixture.conversation().await;
    let charge = summary_charge(&fixture, fixture.user, Some(conversation));
    let tokens = crate::services::llm_usage_gate::TokenCounts::reported(100, 20);
    let attempts = AtomicUsize::new(0);
    let (db, charge_ref, attempts_ref) = (&fixture.state.database, &charge, &attempts);

    let written = charge
        .write_with_retries(move |conversation_id| {
            let attempt = attempts_ref.fetch_add(1, Ordering::SeqCst);
            async move {
                charge_ref.insert_row(db, tokens, conversation_id).await?;
                if attempt == 0 {
                    return Err(DbErr::Conn(RuntimeErr::Internal(
                        "connection closed after commit".to_string(),
                    )));
                }
                Ok(())
            }
        })
        .await;
    let ledger = fixture.ledger().await;
    let attempts = attempts.load(Ordering::SeqCst);
    fixture.cleanup().await;
    assert!(written.is_ok(), "{written:?}");
    assert_eq!(attempts, 2, "the lost acknowledgement is retried");
    assert_eq!(ledger.len(), 1, "the retry must not add a second charge");
    assert_eq!(ledger[0].cost_usd, chat_cost());
}

async fn start_new_chat(fixture: &Fixture) -> bool {
    start_new_chat_for(fixture, &fixture.engine_key, TEXT_MODEL).await
}

async fn start_new_chat_for(fixture: &Fixture, provider: &str, model: &str) -> bool {
    start_chat_for(fixture, provider, model, None).await
}

async fn start_chat_for(
    fixture: &Fixture,
    provider: &str,
    model: &str,
    conversation: Option<Uuid>,
) -> bool {
    send_chat(
        fixture,
        json!({
            "provider": provider,
            "model_name": model,
            "messages": [{ "role": "user", "content": "Plan a budget", "files": [] }]
        }),
        conversation,
    )
    .await
}

async fn chat_in_project(fixture: &Fixture, project: Uuid, conversation: Option<Uuid>) -> bool {
    send_chat(
        fixture,
        json!({
            "provider": fixture.engine_key,
            "model_name": TEXT_MODEL,
            "project_id": project,
            "messages": [{ "role": "user", "content": "Plan a budget", "files": [] }]
        }),
        conversation,
    )
    .await
}

fn claims(user_id: Uuid) -> crate::auth::claims::Claims {
    crate::auth::claims::Claims {
        sub: "spend@example.invalid".into(),
        name: None,
        user_id,
        exp: usize::MAX,
    }
}

async fn send_chat(fixture: &Fixture, body: serde_json::Value, conversation: Option<Uuid>) -> bool {
    match chat_events(fixture, body, conversation).await {
        Ok(text) => {
            assert!(!text.contains("ai_error"), "chat failed: {text}");
            true
        }
        Err(crate::error::AppError::DbTimeout) => false,
        Err(error) => panic!("unexpected chat error: {error:?}"),
    }
}

async fn chat_events(
    fixture: &Fixture,
    body: serde_json::Value,
    conversation: Option<Uuid>,
) -> Result<String, crate::error::AppError> {
    use axum::{Json, extract::State, response::IntoResponse};
    let input = serde_json::from_value(body).expect("chat input");
    let response = crate::handlers::chat_stream::handle_chat_stream(
        claims(fixture.user),
        conversation.map(axum::extract::Path),
        State(fixture.state.clone()),
        None,
        Json(input),
    )
    .await?;
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        axum::body::to_bytes(response.into_response().into_body(), 1024 * 1024),
    )
    .await
    .expect("chat finishes")
    .expect("chat body");
    Ok(String::from_utf8(body.to_vec()).unwrap())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DuringTheTool {
    Nothing,
    Rename,
    DeleteKey,
    DeleteEngine,
}

impl DuringTheTool {
    async fn happen(self, state: &SharedState, engine_key: &str, admin: Uuid) {
        use axum::extract::{Path, State};
        let edit = match self {
            Self::Nothing => return,
            Self::DeleteEngine => {
                crate::handlers::admin_ai_plugins::delete_ai_engine(
                    claims(admin),
                    State(state.clone()),
                    Path(engine_key.to_string()),
                )
                .await
                .expect("engine deleted");
                return;
            }
            Self::Rename => r#""displayName" = 'Renamed'"#,
            Self::DeleteKey => r#""apiKey" = NULL, "isEnabled" = false"#,
        };
        state
            .database
            .execute_unprepared(&format!(
                r#"UPDATE ai_engines SET {edit}, "updatedAt" = now() WHERE "engineKey" = '{engine_key}'"#
            ))
            .await
            .expect("engine edit");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn listing_models_does_not_use_a_key_deleted_after_the_lookup() {
    use axum::{
        extract::{Query, State},
        response::IntoResponse,
    };
    for (deleted, requests) in [(false, 1), (true, 0)] {
        let fixture = Fixture::new(false).await;
        fixture
            .db
            .execute_unprepared(&format!(
                r#"UPDATE ai_engines SET "apiKey" = 'fixture-only' WHERE id = '{}'"#,
                fixture.engine_id
            ))
            .await
            .expect("engine key");
        *fixture.calls.delete_key_after_lookup.lock().unwrap() =
            deleted.then(|| fixture.db.clone());
        let response = crate::handlers::models::get_list_models(
            claims(fixture.user),
            State(fixture.state.clone()),
            Query(serde_json::from_value(json!({})).unwrap()),
        )
        .await
        .into_response();
        let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .expect("models body");
        let listed = String::from_utf8(body.to_vec())
            .unwrap()
            .contains(&fixture.engine_key);
        let sent = fixture.calls.listings.load(Ordering::SeqCst);
        let hook_ran = fixture
            .calls
            .delete_key_after_lookup
            .lock()
            .unwrap()
            .is_none();
        fixture.cleanup().await;
        assert!(hook_ran, "the key was deleted after the lookup");
        assert_eq!(sent, requests, "key deleted: {deleted}");
        assert_eq!(listed, !deleted);
    }
}

// A connector whose tool call returns only after the engine was edited.
async fn serve_tool(
    fixture: &Fixture,
    during: DuringTheTool,
) -> (String, tokio::task::JoinHandle<()>) {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    let (state, calls, engine_key, admin) = (
        fixture.state.clone(),
        fixture.calls.clone(),
        fixture.engine_key.clone(),
        fixture.user,
    );
    let router = Router::new().route(
        "/mcp",
        post(move |Json(message): Json<serde_json::Value>| {
            let (state, calls, engine_key) = (state.clone(), calls.clone(), engine_key.clone());
            async move {
                if message.get("id").is_none() {
                    return StatusCode::ACCEPTED.into_response();
                }
                let result = if message["method"] == "initialize" {
                    json!({"protocolVersion": message["params"]["protocolVersion"],
                        "capabilities": {"tools": {}}, "serverInfo": {"name": "notes", "version": "1"}})
                } else {
                    calls.tool_runs.fetch_add(1, Ordering::SeqCst);
                    during.happen(&state, &engine_key, admin).await;
                    json!({"content": [{"type": "text", "text": "found"}]})
                };
                Json(json!({"jsonrpc": "2.0", "id": message["id"], "result": result}))
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, server)
}

async fn tool_approval_turn(
    fixture: &Fixture,
    connector: Uuid,
    conversation: Uuid,
    tool_prompts: bool,
    decision: Option<crate::dto::chat_stream::ToolDecision>,
) -> Vec<(String, serde_json::Value)> {
    use crate::dto::chat_stream::ToolDecisionRequest;
    use axum::{
        Json,
        extract::{Path, State},
        response::IntoResponse,
    };
    use futures_util::StreamExt;
    *fixture.calls.tool_to_call.lock().unwrap() = Some(crate::services::mcp_tools::mcp_tool_name(
        &connector,
        "update_note",
    ));
    let input = serde_json::from_value(json!({
        "provider": fixture.engine_key, "model_name": TEXT_MODEL,
        "selected_mcp_servers": [connector], "tool_prompts": tool_prompts,
        "messages": [{ "role": "user", "content": "Update my note", "files": [] }]
    }))
    .unwrap();
    let response = crate::handlers::chat_stream::handle_chat_stream(
        claims(fixture.user),
        Some(Path(conversation)),
        State(fixture.state.clone()),
        None,
        Json(input),
    )
    .await
    .unwrap();
    let mut stream = response.into_response().into_body().into_data_stream();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut events = Vec::new();
        let mut buffer = Vec::new();
        let mut message_id = None;
        while let Some(chunk) = stream.next().await {
            buffer.extend_from_slice(&chunk.unwrap());
            while let Some(end) = buffer.windows(2).position(|pair| pair == b"\n\n") {
                let frame = std::str::from_utf8(&buffer[..end]).unwrap();
                let event = frame
                    .lines()
                    .find_map(|line| line.strip_prefix("event: "))
                    .map(|name| name.trim_matches('"'));
                let data = frame.lines().find_map(|line| line.strip_prefix("data: "));
                if let (Some(event), Some(data)) = (event, data) {
                    let data: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
                    if event == "message_start" {
                        message_id =
                            Some(serde_json::from_value(data["message_id"].clone()).unwrap());
                    }
                    if event == "mcp_approval_required" {
                        let decision =
                            decision.expect("no approval should be offered on this turn");
                        let (status, _) = crate::handlers::chat_stream::decide_tool_approval(
                            claims(fixture.user),
                            State(fixture.state.clone()),
                            Path(message_id.expect("message start")),
                            Json(ToolDecisionRequest {
                                tool_id: data["tool_id"].as_str().unwrap().into(),
                                prompt_id: serde_json::from_value(data["prompt_id"].clone())
                                    .unwrap(),
                                decision,
                            }),
                        )
                        .await
                        .unwrap();
                        assert_eq!(status, axum::http::StatusCode::ACCEPTED);
                    }
                    events.push((event.to_string(), data));
                }
                buffer.drain(..end + 2);
            }
        }
        events
    })
    .await
    .expect("tool prompt turn finishes")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn mcp_write_prompts_wait_for_sign_in_and_only_successful_calls_grant_access() {
    use crate::{
        dto::chat_stream::ToolDecision,
        models::{mcp_executions, mcp_servers},
        services::mcp_access::chat_allows_tool,
    };
    let fixture = Fixture::new(false).await;
    let (url, server) = serve_tool(&fixture, DuringTheTool::Nothing).await;
    let connector = Uuid::new_v4();
    fixture.db.execute_unprepared(&format!(r#"
        UPDATE ai_engines SET "apiKey" = 'fixture-only' WHERE id = '{engine}';
        INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
            SELECT gen_random_uuid(), '{user}', id, NULL, '{user}', now(), now() FROM roles WHERE name = 'Super Admin';
        INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", url, "clientId", enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
            VALUES ('{connector}', 'Notes-{connector}', 'http',
                '{{"oauth":{{"auth_url":"https://id.example/authorize","token_url":"https://id.example/token","redirect_url":"https://app.example/mcp/oauth/callback","scopes":[]}}}}',
                '{url}', 'fixture-client', true, 1, 'all_users', now(), now());
        INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
            VALUES (gen_random_uuid(), '{connector}', 'Notes-{connector}', 'update_note', 'update_note', '{{}}', '{{}}', true, false, true, now(), now());"#,
        engine = fixture.engine_id, user = fixture.user)).await.unwrap();
    fixture.register_with_tools().await;
    let row = mcp_servers::Entity::find_by_id(connector)
        .one(&fixture.db)
        .await
        .unwrap()
        .unwrap();
    fixture.state.upsert_mcp_client(&row).await;
    let conversation = fixture.conversation().await;
    let events = tool_approval_turn(&fixture, connector, conversation, true, None).await;
    assert!(events.iter().any(|(name, _)| name == "mcp_oauth_required"));
    assert!(
        !chat_allows_tool(
            &fixture.db,
            conversation,
            fixture.user,
            connector,
            "update_note"
        )
        .await
    );
    assert_eq!(fixture.calls.tool_runs.load(Ordering::SeqCst), 0);

    // Switch the test connector to the local mock's no-auth transport.
    fixture.db.execute_unprepared(&format!(r#"UPDATE mcp_servers SET "connectionConfig" = '{{}}', "clientId" = NULL WHERE id = '{connector}'"#)).await.unwrap();
    let row = mcp_servers::Entity::find_by_id(connector)
        .one(&fixture.db)
        .await
        .unwrap()
        .unwrap();
    fixture.state.upsert_mcp_client(&row).await;

    let denied = tool_approval_turn(
        &fixture,
        connector,
        conversation,
        true,
        Some(ToolDecision::Deny),
    )
    .await;
    assert!(
        denied
            .iter()
            .any(|(name, data)| name == "mcp_prompt_resolved" && data["decision"] == "deny")
    );
    assert!(denied.iter().any(|(name, data)| name == "tool_result" && data["tool_result"]["state"] == "declined"));
    let log = mcp_executions::Entity::find()
        .filter(mcp_executions::Column::ServerId.eq(connector))
        .order_by_desc(mcp_executions::Column::CreatedAt)
        .one(&fixture.db)
        .await
        .unwrap()
        .unwrap();
    assert!(log.is_error);
    assert!(
        !chat_allows_tool(
            &fixture.db,
            conversation,
            fixture.user,
            connector,
            "update_note"
        )
        .await
    );
    assert_eq!(fixture.calls.tool_runs.load(Ordering::SeqCst), 0);

    let allowed = tool_approval_turn(
        &fixture,
        connector,
        conversation,
        true,
        Some(ToolDecision::AllowAlways),
    )
    .await;
    assert!(allowed.iter().any(|(name, data)| name == "mcp_prompt_resolved" && data["decision"] == "allow_always"));
    assert!(
        chat_allows_tool(
            &fixture.db,
            conversation,
            fixture.user,
            connector,
            "update_note"
        )
        .await
    );
    tool_approval_turn(&fixture, connector, conversation, true, None).await;
    assert_eq!(fixture.calls.tool_runs.load(Ordering::SeqCst), 2);

    // A webapp from before 1.0.5 can't show the prompt, so its writes must run instead of hanging.
    let older_client = fixture.conversation().await;
    let events = tool_approval_turn(&fixture, connector, older_client, false, None).await;
    assert!(
        events
            .iter()
            .any(|(name, data)| name == "tool_result" && data["tool_result"]["state"] == "done")
    );
    assert_eq!(fixture.calls.tool_runs.load(Ordering::SeqCst), 3);

    server.abort();
    fixture
        .db
        .execute_unprepared(&format!(
            r#"
        DELETE FROM mcp_executions WHERE "serverId" = '{connector}';
        DELETE FROM mcp_oauth_states WHERE "serverId" = '{connector}';
        DELETE FROM mcp_tools WHERE "serverId" = '{connector}';
        DELETE FROM mcp_servers WHERE id = '{connector}';
        DELETE FROM user_role_assignments WHERE "userId" = '{}';"#,
            fixture.user
        ))
        .await
        .unwrap();
    fixture.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_key_deleted_during_a_tool_call_is_not_used_for_the_next_round() {
    for (during, continued) in [
        (DuringTheTool::Nothing, 1),
        (DuringTheTool::Rename, 1),
        (DuringTheTool::DeleteKey, 0),
        (DuringTheTool::DeleteEngine, 0),
    ] {
        let fixture = Fixture::new(false).await;
        let (url, server) = serve_tool(&fixture, during).await;
        let connector = Uuid::new_v4();
        fixture
            .db
            .execute_unprepared(&format!(
                r#"UPDATE ai_engines SET "apiKey" = 'fixture-only' WHERE id = '{}';
                   INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                     SELECT gen_random_uuid(), '{user}', id, NULL, '{user}', now(), now() FROM roles WHERE name = 'Super Admin';
                   INSERT INTO mcp_servers (id, name, "transportType", "connectionConfig", url, enabled, "toolCount", "defaultAccess", "createdAt", "updatedAt")
                     VALUES ('{connector}', 'Notes', 'http', '{{}}', '{url}', true, 1, 'all_users', now(), now());
                   INSERT INTO mcp_tools (id, "serverId", "serverName", name, "originalName", "inputSchema", parameters, enabled, "isReadOnly", "inheritAccessFromServer", "createdAt", "updatedAt")
                     VALUES (gen_random_uuid(), '{connector}', 'Notes', 'search', 'search', '{{}}', '{{}}', true, true, true, now(), now());"#,
                fixture.engine_id,
                user = fixture.user,
            ))
            .await
            .expect("connector fixture");
        let server_row = crate::models::mcp_servers::Entity::find_by_id(connector)
            .one(&fixture.db)
            .await
            .expect("connector lookup")
            .expect("connector row");
        fixture.state.upsert_mcp_client(&server_row).await;
        fixture.register_with_tools().await;
        *fixture.calls.tool_to_call.lock().unwrap() = Some(
            crate::services::mcp_tools::mcp_tool_name(&connector, "search"),
        );

        let events = chat_events(
            &fixture,
            json!({
                "provider": fixture.engine_key,
                "model_name": TEXT_MODEL,
                "selected_mcp_servers": [connector],
                "messages": [{ "role": "user", "content": "Search my notes", "files": [] }]
            }),
            None,
        )
        .await
        .expect("chat starts");
        let (ran, sent) = (
            fixture.calls.tool_runs.load(Ordering::SeqCst),
            fixture.calls.continued.load(Ordering::SeqCst),
        );
        server.abort();
        fixture
            .db
            .execute_unprepared(&format!(
                r#"DELETE FROM mcp_executions WHERE "serverId" = '{connector}';
                   DELETE FROM mcp_tools WHERE "serverId" = '{connector}';
                   DELETE FROM mcp_servers WHERE id = '{connector}';
                   DELETE FROM user_role_assignments WHERE "userId" = '{}';"#,
                fixture.user
            ))
            .await
            .expect("connector cleanup");
        fixture.cleanup().await;
        assert_eq!(ran, 1, "{during:?}: {events}");
        assert_eq!(sent, continued, "{during:?}: {events}");
        assert_eq!(events.contains("ai_error"), continued == 0, "{during:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn gateway_chats_do_not_generate_or_charge_a_background_title() {
    let fixture = Fixture::new(false).await;
    let model = "openai/seer";
    fixture.db.execute_unprepared(&format!(
        r#"UPDATE ai_engines SET "engineKey" = 'grengin', "defaultModel" = '{model}', "whitelistModels" = ARRAY['{model}'] WHERE id = '{}';
           UPDATE department_allowed_models SET provider = 'grengin', model = '{model}' WHERE "departmentId" = '{}';"#,
        fixture.engine_id, fixture.department
    )).await.expect("gateway engine");
    fixture
        .state
        .settings
        .set_ai_engine_cache("grengin".into(), None, true, vec![model.to_string()])
        .await;
    let mut descriptor = fixture
        .state
        .provider_registry
        .get_by_str(&fixture.engine_key)
        .await
        .unwrap()
        .descriptor()
        .clone();
    descriptor.id = ProviderId::new("grengin");
    fixture
        .state
        .provider_registry
        .register(Arc::new(FakeProvider {
            descriptor,
            calls: fixture.calls.clone(),
            text_model: model.to_string(),
        }))
        .await;

    let started = start_new_chat_for(&fixture, "grengin", model).await;
    let conversations = user_conversations(&fixture).await;
    let ledger = fixture.ledger().await;
    let calls = fixture.calls.chat.load(Ordering::SeqCst);
    fixture.cleanup().await;
    assert!(started);
    assert_eq!(
        calls, 1,
        "only the requested answer, never a background title, may use the gateway"
    );
    assert!(
        charges_for(&ledger, "title_generation").is_empty(),
        "a gateway title must not create a local charge"
    );
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].title.as_deref(), Some("Plan a budget"));
    assert_eq!(
        conversations[0].metadata.as_ref().unwrap()["fundingSource"],
        "grengin"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn project_retrieval_reuses_one_billed_query_and_keeps_source_names_private() {
    use crate::services::rag::{build_project_retrieval_prompt, embed_retrieval_query};

    let fixture = Fixture::new(false).await;
    let source_id = fixture.project_source().await;
    let source = fixture.source_status(source_id).await;
    assert_eq!(source.processing_status, "ready");
    let conversation = fixture.conversation().await;
    let query = embed_retrieval_query(
        &fixture.state,
        fixture.user,
        conversation,
        "quarterly budgets",
    )
    .await
    .unwrap()
    .expect("shared query");
    let private =
        build_project_retrieval_prompt(&fixture.state, &[source.project_id], &query, 3, false)
            .await
            .unwrap()
            .expect("private project context")
            .fit(usize::MAX)
            .unwrap();
    let named =
        build_project_retrieval_prompt(&fixture.state, &[source.project_id], &query, 3, true)
            .await
            .unwrap()
            .expect("named project context")
            .fit(usize::MAX)
            .unwrap();
    let ledger = fixture.ledger().await;
    fixture.cleanup().await;
    assert!(private.contains("Fixture notes"));
    assert!(!private.contains("scan.png"));
    assert!(named.contains("scan.png"));
    let queries = charges_for(&ledger, "query_embedding");
    assert_eq!(queries.len(), 1);
    assert!(queries.iter().all(|row| row.cost_usd == embedding_cost()));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn own_key_embeddings_are_priced_and_charged_under_the_resolved_model() {
    use crate::services::rag::generate_embeddings;

    let fixture = Fixture::new(false).await;
    let gateway_id = Uuid::new_v4();
    let qualified = format!("openai/{EMBED_MODEL}");
    fixture.db.execute_unprepared(&format!(
        r#"UPDATE ai_engines SET "engineKey" = 'openai', "apiKey" = 'fixture-only', "whitelistModels" = ARRAY['{TEXT_MODEL}'] WHERE id = '{}';
           INSERT INTO ai_engines (id, "displayName", "isEnabled", "engineKey", "apiKeyStatus", "whitelistModels", "defaultModel", "createdAt", "updatedAt")
             VALUES ('{gateway_id}', 'Gateway fixture', true, 'grengin', 'not_configured', ARRAY['openai/{TEXT_MODEL}'], 'openai/{TEXT_MODEL}', now(), now());"#,
        fixture.engine_id
    )).await.expect("own-key routing fixtures");
    let mut descriptor = fixture
        .state
        .provider_registry
        .get_by_str(&fixture.engine_key)
        .await
        .unwrap()
        .descriptor()
        .clone();
    descriptor.id = ProviderId::new("openai");
    fixture
        .state
        .provider_registry
        .register(Arc::new(FakeProvider {
            descriptor,
            calls: fixture.calls.clone(),
            text_model: TEXT_MODEL.to_string(),
        }))
        .await;
    let result = generate_embeddings(
        &fixture.state,
        &EmbeddingSettings {
            provider: "grengin".into(),
            model: qualified,
            dimensions: Some(1536),
            is_enabled: true,
        },
        UsageSubject {
            user_id: fixture.user,
            purpose: UsagePurpose::QueryEmbedding,
            conversation_id: None,
        },
        vec!["A query about budgets".into()],
    )
    .await;
    let ledger = fixture.ledger().await;
    let calls = fixture.calls.embed.load(Ordering::SeqCst);
    fixture
        .db
        .execute_unprepared(&format!("DELETE FROM ai_engines WHERE id = '{gateway_id}'"))
        .await
        .expect("remove gateway fixture");
    fixture.cleanup().await;
    assert!(result.unwrap().is_some());
    assert_eq!(calls, 1);
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].model_provider, "openai");
    assert_eq!(ledger[0].model_name, EMBED_MODEL);
    assert_eq!(ledger[0].cost_usd, embedding_cost());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn background_models_use_own_keys_and_private_summaries_never_fall_to_gateway() {
    use crate::services::task_models::{TaskCapability, select_summary_model, select_task_model};
    let mut fixture = Fixture::new(false).await;
    let direct_id = Uuid::new_v4();
    let qualified = format!("openai/{TEXT_MODEL}");
    fixture.db.execute_unprepared(&format!(r#"
        UPDATE ai_engines SET "engineKey" = 'grengin', "whitelistModels" = ARRAY['{qualified}'], "defaultModel" = '{qualified}' WHERE id = '{}';
        INSERT INTO ai_engines (id, "displayName", "isEnabled", "engineKey", "apiKey", "apiKeyStatus", "whitelistModels", "defaultModel", "createdAt", "updatedAt")
        VALUES ('{direct_id}', 'Own key', true, 'openai', 'fixture-only', 'valid', ARRAY['{TEXT_MODEL}'], '{TEXT_MODEL}', now() + interval '1 second', now());
        UPDATE department_allowed_models SET provider = 'openai', model = '{TEXT_MODEL}' WHERE "departmentId" = '{}';
    "#, fixture.engine_id, fixture.department)).await.unwrap();
    let descriptor = fixture
        .state
        .provider_registry
        .get_by_str(&fixture.engine_key)
        .await
        .unwrap()
        .descriptor()
        .clone();
    for (key, model) in [("grengin", qualified.as_str()), ("openai", TEXT_MODEL)] {
        let mut descriptor = descriptor.clone();
        descriptor.id = ProviderId::new(key);
        fixture
            .state
            .provider_registry
            .register(Arc::new(FakeProvider {
                descriptor,
                calls: fixture.calls.clone(),
                text_model: model.into(),
            }))
            .await;
        fixture
            .state
            .settings
            .set_ai_engine_cache(key.into(), None, true, vec![model.into()])
            .await;
    }
    let selected = select_task_model(&fixture.state, fixture.user, TaskCapability::Document)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (selected.provider_key.as_str(), selected.model.as_str()),
        ("openai", TEXT_MODEL)
    );
    let rag = &mut Arc::get_mut(&mut fixture.state).unwrap().settings.rag;
    rag.summary_llm_provider = Some("grengin".into());
    rag.summary_llm_model = Some(qualified.clone());
    let summary = select_summary_model(&fixture.state, fixture.user, "openai", TEXT_MODEL)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.provider_key, "openai");
    fixture
        .db
        .execute_unprepared(&format!(
            r#"UPDATE ai_engines SET "isEnabled" = false WHERE id = '{direct_id}'"#
        ))
        .await
        .unwrap();
    fixture
        .state
        .settings
        .set_ai_engine_cache("openai".into(), None, false, vec![TEXT_MODEL.into()])
        .await;
    let rag = &mut Arc::get_mut(&mut fixture.state).unwrap().settings.rag;
    rag.summary_llm_provider = None;
    rag.summary_llm_model = None;
    assert_eq!(
        select_summary_model(&fixture.state, fixture.user, "grengin", &qualified)
            .await
            .unwrap()
            .unwrap()
            .provider_key,
        "grengin",
        "gateway conversations retain their existing summary route"
    );
    assert!(
        select_summary_model(&fixture.state, fixture.user, "openai", TEXT_MODEL)
            .await
            .unwrap()
            .is_none()
    );
    let rag = &mut Arc::get_mut(&mut fixture.state).unwrap().settings.rag;
    rag.summary_llm_model = Some(qualified.clone());
    assert!(
        select_summary_model(&fixture.state, fixture.user, "openai", TEXT_MODEL)
            .await
            .unwrap()
            .is_none(),
        "a model-only override does not authorize gateway use"
    );
    Arc::get_mut(&mut fixture.state)
        .unwrap()
        .settings
        .rag
        .summary_llm_provider = Some("Grengin".into());
    let summary = select_summary_model(&fixture.state, fixture.user, "openai", TEXT_MODEL)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.provider_key, "grengin");
    assert_eq!(summary.model, qualified);
    Arc::get_mut(&mut fixture.state)
        .unwrap()
        .settings
        .rag
        .summary_llm_model = Some("openai/not-allowed".into());
    assert!(
        select_summary_model(&fixture.state, fixture.user, "openai", TEXT_MODEL)
            .await
            .unwrap()
            .is_none(),
        "an invalid explicit preference cannot authorize automatic gateway fallback"
    );
    Arc::get_mut(&mut fixture.state)
        .unwrap()
        .settings
        .rag
        .summary_llm_model = Some(qualified.clone());
    for (enabled, whitelist, allowed_model) in [
        (false, vec![qualified.clone()], TEXT_MODEL),
        (true, Vec::new(), TEXT_MODEL),
        (true, vec![qualified.clone()], "forbidden"),
    ] {
        fixture
            .state
            .settings
            .set_ai_engine_cache("grengin".into(), None, enabled, whitelist)
            .await;
        fixture
            .db
            .execute_unprepared(&format!(
                r#"UPDATE department_allowed_models SET model = '{allowed_model}' WHERE "departmentId" = '{}'"#,
                fixture.department
            ))
            .await
            .unwrap();
        assert!(
            select_summary_model(&fixture.state, fixture.user, "openai", TEXT_MODEL)
                .await
                .unwrap()
                .is_none(),
            "explicit gateway configuration must still honor enablement, whitelist and department policy"
        );
    }
    assert_eq!(fixture.calls.chat.load(Ordering::SeqCst), 0);
    fixture
        .db
        .execute_unprepared(&format!("DELETE FROM ai_engines WHERE id = '{direct_id}'"))
        .await
        .unwrap();
    fixture.cleanup().await;
}

async fn user_conversations(fixture: &Fixture) -> Vec<crate::models::conversations::Model> {
    crate::models::conversations::Entity::find()
        .filter(crate::models::conversations::Column::UserId.eq(fixture.user))
        .all(&fixture.db)
        .await
        .expect("conversations")
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn unpriced_embeddings_run_for_budgeted_uploads_and_are_explicitly_marked_free() {
    let fixture = Fixture::new(false).await;
    fixture
        .calls
        .omit_embedding_price
        .store(true, Ordering::SeqCst);
    let source = fixture.project_source().await;
    let status = fixture.source_status(source).await;
    let ledger = fixture.ledger().await;
    fixture.cleanup().await;
    assert_eq!(status.processing_status, "ready");
    let embeddings = charges_for(&ledger, "source_embedding");
    assert_eq!(embeddings.len(), 1);
    assert_eq!(embeddings[0].cost_usd, Decimal::ZERO);
    assert_eq!(
        embeddings[0].metadata.as_ref().unwrap()["unpricedEmbedding"],
        true
    );
    assert_eq!(
        charges_for(&ledger, "source_extraction")[0].cost_usd,
        chat_cost()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn unpriced_text_models_and_invalid_embedding_prices_are_not_made_free() {
    let fixture = Fixture::new(false).await;
    fixture.calls.omit_text_price.store(true, Ordering::SeqCst);
    let source = fixture.project_source().await;
    assert_eq!(
        fixture.source_status(source).await.processing_status,
        "error"
    );
    assert_eq!(fixture.calls.chat.load(Ordering::SeqCst), 0);
    fixture
        .calls
        .invalid_embedding_price
        .store(true, Ordering::SeqCst);
    let config = fixture.state.settings.get_embedding_config().await.unwrap();
    let result = crate::services::rag::generate_embeddings(
        &fixture.state,
        &config,
        UsageSubject {
            user_id: fixture.user,
            purpose: UsagePurpose::QueryEmbedding,
            conversation_id: None,
        },
        vec!["query".into()],
    )
    .await;
    let ledger = fixture.ledger().await;
    let calls = fixture.calls.embed.load(Ordering::SeqCst);
    fixture.cleanup().await;
    assert!(result.is_err());
    assert_eq!(calls, 0);
    assert!(ledger.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn query_charge_failure_discards_context_but_keeps_the_message() {
    let fixture = Fixture::new(false).await;
    let conversation = fixture.conversation().await;
    let trigger = format!("reject_query_{}", fixture.user.simple());
    fixture.db.execute_unprepared(&format!(r#"CREATE FUNCTION {trigger}() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF NEW."userId" = '{}' AND NEW.metadata->>'purpose' = 'query_embedding' THEN RAISE EXCEPTION 'ledger unavailable'; END IF; RETURN NEW; END $$;
        CREATE TRIGGER {trigger} BEFORE INSERT ON usage_logs FOR EACH ROW EXECUTE FUNCTION {trigger}();"#, fixture.user)).await.unwrap();
    let started = start_chat_for(
        &fixture,
        &fixture.engine_key,
        TEXT_MODEL,
        Some(conversation),
    )
    .await;
    let rows = crate::models::messages::Entity::find()
        .filter(crate::models::messages::Column::ConversationId.eq(conversation))
        .all(&fixture.db)
        .await
        .unwrap();
    let ledger = fixture.ledger().await;
    let calls = fixture.calls.embed.load(Ordering::SeqCst);
    fixture
        .db
        .execute_unprepared(&format!(
            "DROP TRIGGER {trigger} ON usage_logs; DROP FUNCTION {trigger}();"
        ))
        .await
        .unwrap();
    fixture.cleanup().await;
    assert!(started);
    assert!(calls >= 1);
    assert!(charges_for(&ledger, "query_embedding").is_empty());
    assert!(rows.iter().any(
        |message| message.role == ChatRole::User && message.message_content == "Plan a budget"
    ));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_chat_with_five_linked_projects_embeds_and_charges_the_query_once() {
    let fixture = Fixture::new(false).await;
    let conversation = fixture.conversation().await;
    for _ in 0..5 {
        let source = fixture.project_source().await;
        let project = fixture.source_status(source).await.project_id;
        fixture.db.execute_unprepared(&format!(r#"INSERT INTO conversation_projects (id, "conversationId", "projectId", "createdAt")
            VALUES ('{}', '{conversation}', '{project}', now())"#, Uuid::new_v4())).await.unwrap();
    }
    let before = fixture.calls.embed.load(Ordering::SeqCst);
    let started = start_chat_for(
        &fixture,
        &fixture.engine_key,
        TEXT_MODEL,
        Some(conversation),
    )
    .await;
    let after = fixture.calls.embed.load(Ordering::SeqCst);
    let ledger = fixture.ledger().await;
    fixture.cleanup().await;
    assert!(started);
    assert!(after > before);
    assert_eq!(charges_for(&ledger, "query_embedding").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn disallowed_summary_preferences_fall_back_to_an_allowed_model() {
    use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
    for denied_by_department in [false, true] {
        let mut fixture = Fixture::new(false).await;
        let alternate_id = Uuid::new_v4();
        let alternate_key = format!("summary-{}", alternate_id.simple());
        let mut alternate = crate::models::ai_engines::Entity::find_by_id(fixture.engine_id)
            .one(&fixture.db)
            .await
            .unwrap()
            .unwrap()
            .into_active_model();
        alternate.id = Set(alternate_id);
        alternate.engine_key = Set(alternate_key.clone());
        alternate.created_at = Set(Utc::now() + Duration::seconds(1));
        alternate.insert(&fixture.db).await.unwrap();
        let mut descriptor = fixture
            .state
            .provider_registry
            .get_by_str(&fixture.engine_key)
            .await
            .unwrap()
            .descriptor()
            .clone();
        descriptor.id = ProviderId::new(alternate_key.clone());
        fixture
            .state
            .provider_registry
            .register(Arc::new(FakeProvider {
                descriptor,
                calls: fixture.calls.clone(),
                text_model: TEXT_MODEL.into(),
            }))
            .await;
        fixture
            .state
            .settings
            .set_ai_engine_cache(alternate_key.clone(), None, true, vec![TEXT_MODEL.into()])
            .await;
        let rag = &mut Arc::get_mut(&mut fixture.state).unwrap().settings.rag;
        rag.summary_llm_provider = Some(if denied_by_department {
            alternate_key
        } else {
            fixture.engine_key.clone()
        });
        rag.summary_llm_model = Some(if denied_by_department {
            TEXT_MODEL.into()
        } else {
            "not-whitelisted".into()
        });
        let conversation = fixture.conversation().await;
        for index in 0..4 {
            fixture
                .message(conversation, ChatRole::User, index, "0")
                .await;
        }
        update_conversation_summary(
            &fixture.state,
            fixture.user,
            conversation,
            &fixture.engine_key,
            TEXT_MODEL,
        )
        .await
        .unwrap();
        let summary = conversation_summaries::Entity::find()
            .filter(conversation_summaries::Column::ConversationId.eq(conversation))
            .one(&fixture.db)
            .await
            .unwrap();
        let ledger = fixture.ledger().await;
        crate::models::ai_engines::Entity::delete_by_id(alternate_id)
            .exec(&fixture.db)
            .await
            .unwrap();
        let engine_key = fixture.engine_key.clone();
        fixture.cleanup().await;
        assert!(summary.is_some());
        assert_eq!(
            charges_for(&ledger, "conversation_summary")[0].model_provider,
            engine_key
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_generated_title_is_published_once_charged() {
    let fixture = Fixture::new(false).await;

    let started = start_new_chat(&fixture).await;
    let conversations = user_conversations(&fixture).await;
    let ledger = fixture.ledger().await;
    let owner = fixture.owner();
    fixture.cleanup().await;
    assert!(started);
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].title.as_deref(),
        Some("Fixture notes about quarterly budgets and owners.")
    );
    let titles = charges_for(&ledger, "title_generation");
    assert_one_charge(&titles, &owner, TEXT_MODEL, chat_cost());
    assert_eq!(titles[0].conversation_id, Some(conversations[0].id));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn title_publication_failure_keeps_the_charged_chat_and_user_message() {
    let fixture = Fixture::new(false).await;
    let trigger = format!("reject_title_{}", fixture.user.simple());
    fixture.db.execute_unprepared(&format!(
        r#"CREATE FUNCTION {trigger}() RETURNS trigger LANGUAGE plpgsql AS $$
          BEGIN IF NEW."userId" = '{}' THEN RAISE EXCEPTION 'title unavailable'; END IF; RETURN NEW; END $$;
          CREATE TRIGGER {trigger} BEFORE UPDATE OF title ON conversations FOR EACH ROW EXECUTE FUNCTION {trigger}();"#,
        fixture.user
    )).await.unwrap();
    let started = start_new_chat(&fixture).await;
    let conversations = user_conversations(&fixture).await;
    let ledger = fixture.ledger().await;
    let messages = crate::models::messages::Entity::find()
        .filter(crate::models::messages::Column::ConversationId.eq(conversations[0].id))
        .all(&fixture.db)
        .await
        .unwrap();
    fixture
        .db
        .execute_unprepared(&format!(
            "DROP TRIGGER {trigger} ON conversations; DROP FUNCTION {trigger}();"
        ))
        .await
        .unwrap();
    fixture.cleanup().await;
    assert!(started);
    assert_eq!(conversations[0].title.as_deref(), Some("Plan a budget"));
    assert_eq!(charges_for(&ledger, "title_generation").len(), 1);
    assert!(messages.iter().any(
        |message| message.role == ChatRole::User && message.message_content == "Plan a budget"
    ));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn deleting_a_summarized_message_drops_the_summary_and_preserves_spend() {
    let fixture = Fixture::new(false).await;
    let chat = fixture.conversation().await;
    let first = fixture.message(chat, ChatRole::User, 0, "0").await;
    for order in 1..4 {
        fixture
            .message(chat, ChatRole::Assistant, order, "0.01")
            .await;
    }
    update_conversation_summary(
        &fixture.state,
        fixture.user,
        chat,
        &fixture.engine_key,
        TEXT_MODEL,
    )
    .await
    .unwrap();
    assert!(
        crate::services::rag::load_summary(&fixture.db, chat)
            .await
            .unwrap()
            .is_some()
    );
    let before: Decimal = fixture.ledger().await.iter().map(|row| row.cost_usd).sum();
    crate::services::message_helpers::soft_delete_message(&fixture.db, fixture.user, chat, first)
        .await
        .unwrap();
    let summary = crate::services::rag::load_summary(&fixture.db, chat)
        .await
        .unwrap();
    let after: Decimal = fixture.ledger().await.iter().map(|row| row.cost_usd).sum();
    fixture.cleanup().await;
    assert!(summary.is_none());
    assert_eq!(before, after);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn deleting_any_source_or_the_old_summary_while_summarizing_cannot_resurrect_it() {
    for has_summary in [false, true] {
        let fixture = Fixture::new(false).await;
        let chat = fixture.conversation().await;
        let first = fixture.message(chat, ChatRole::User, 0, "0").await;
        for order in 1..4 {
            fixture.message(chat, ChatRole::Assistant, order, "0").await;
        }
        if has_summary {
            update_conversation_summary(
                &fixture.state,
                fixture.user,
                chat,
                &fixture.engine_key,
                TEXT_MODEL,
            )
            .await
            .unwrap();
            for order in 4..8 {
                fixture.message(chat, ChatRole::Assistant, order, "0").await;
            }
        }
        fixture.calls.pause_chat.store(true, Ordering::SeqCst);
        let (state, user, engine) = (
            fixture.state.clone(),
            fixture.user,
            fixture.engine_key.clone(),
        );
        let generating = tokio::spawn(async move {
            update_conversation_summary(&state, user, chat, &engine, TEXT_MODEL).await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fixture.calls.chat_started.notified(),
        )
        .await
        .unwrap();
        crate::services::message_helpers::soft_delete_message(
            &fixture.db,
            fixture.user,
            chat,
            first,
        )
        .await
        .unwrap();
        fixture.calls.chat_release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), generating)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let summary = crate::services::rag::load_summary(&fixture.db, chat)
            .await
            .unwrap();
        fixture.cleanup().await;
        assert!(
            summary.is_none(),
            "a deleted earlier message must not be retained just because the newest source is still visible"
        );
    }
}

// Only the optional title's charge fails; the main answer must still complete and be charged.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn title_charge_failure_keeps_the_message_and_only_the_fallback_title() {
    let fixture = Fixture::new(false).await;
    let trigger = format!("reject_ledger_{}", fixture.user.simple());
    fixture
        .db
        .execute_unprepared(&format!(
            r#"CREATE FUNCTION {trigger}() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN IF NEW."userId" = '{}' AND NEW.metadata->>'purpose' = 'title_generation' THEN RAISE EXCEPTION 'ledger unavailable'; END IF; RETURN NEW; END $$;
               CREATE TRIGGER {trigger} BEFORE INSERT ON usage_logs FOR EACH ROW EXECUTE FUNCTION {trigger}();"#,
            fixture.user
        ))
        .await
        .expect("failing ledger");

    let started = start_new_chat(&fixture).await;
    let conversations = user_conversations(&fixture).await;
    let ledger = fixture.ledger().await;
    let calls = fixture.calls.chat.load(Ordering::SeqCst);
    let user_messages = crate::models::messages::Entity::find()
        .filter(crate::models::messages::Column::Role.eq(ChatRole::User))
        .all(&fixture.db)
        .await
        .unwrap();
    fixture
        .db
        .execute_unprepared(&format!(
            "DROP TRIGGER {trigger} ON usage_logs; DROP FUNCTION {trigger}();"
        ))
        .await
        .expect("restore ledger");
    fixture.cleanup().await;
    assert!(
        started,
        "a failed optional charge must not fail the message"
    );
    assert_eq!(calls, 2);
    assert!(charges_for(&ledger, "title_generation").is_empty());
    assert!(ledger.iter().any(|row| {
        row.metadata
            .as_ref()
            .is_some_and(|metadata| metadata.get("messageId").is_some())
    }));
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].title.as_deref(), Some("Plan a budget"));
    assert!(
        user_messages
            .iter()
            .any(|message| message.conversation_id == conversations[0].id
                && message.message_content == "Plan a budget")
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn project_sources_reach_both_turns_without_conversation_memory() {
    let fixture = Fixture::with_memory(false, false, 8000).await;
    let source = fixture.source_status(fixture.project_source().await).await;
    assert_eq!(source.processing_status, "ready");
    fixture.calls.chat_requests.lock().unwrap().clear();

    let first = chat_in_project(&fixture, source.project_id, None).await;
    let conversation = user_conversations(&fixture).await[0].id;
    let follow_up = chat_in_project(&fixture, source.project_id, Some(conversation)).await;
    let requests = fixture.calls.chat_requests.lock().unwrap().clone();
    let ledger = fixture.ledger().await;
    fixture.cleanup().await;
    assert!(first && follow_up);
    let with_sources = requests
        .iter()
        .filter(|request| {
            request.contains("Relevant project documents") && request.contains("Fixture notes")
        })
        .count();
    assert_eq!(
        with_sources, 2,
        "both answers must carry the project source"
    );
    assert_eq!(charges_for(&ledger, "query_embedding").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_project_without_searchable_sources_costs_no_embedding_call() {
    let fixture = Fixture::with_memory(false, false, 8000).await;
    let (project, source) = (Uuid::new_v4(), Uuid::new_v4());
    fixture
        .db
        .execute_unprepared(&format!(
            r#"INSERT INTO projects (id, name, category, visibility, "ownerId", "createdAt", "updatedAt")
                 VALUES ('{project}', 'Instructions only', 'general', 'private', '{}', now(), now());
               INSERT INTO project_sources (id, "projectId", "fileName", "fileType", "fileSize", origin, "uploadedAt", "processingStatus")
                 VALUES ('{source}', '{project}', 'broken.pdf', 'application/pdf', 10, 'upload', now(), 'error')"#,
            fixture.user
        ))
        .await
        .expect("project with a failed source");

    let first = chat_in_project(&fixture, project, None).await;
    let conversation = user_conversations(&fixture).await[0].id;
    let follow_up = chat_in_project(&fixture, project, Some(conversation)).await;
    let embeds = fixture.calls.embed.load(Ordering::SeqCst);
    let ledger = fixture.ledger().await;
    fixture.cleanup().await;
    assert!(first && follow_up);
    assert_eq!(embeds, 0);
    assert!(charges_for(&ledger, "query_embedding").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn more_linked_projects_never_add_more_than_top_k_chunks() {
    use crate::services::rag::{build_project_retrieval_prompt, embed_retrieval_query};

    let fixture = Fixture::with_memory(false, false, 8000).await;
    let first = fixture.source_status(fixture.project_source().await).await;
    let second = fixture.source_status(fixture.project_source().await).await;
    let conversation = fixture.conversation().await;
    let query = embed_retrieval_query(&fixture.state, fixture.user, conversation, "budgets")
        .await
        .unwrap()
        .expect("query");
    let both = [first.project_id, second.project_id];
    let one = build_project_retrieval_prompt(&fixture.state, &both, &query, 1, true)
        .await
        .unwrap()
        .expect("context")
        .fit(usize::MAX)
        .unwrap();
    let two = build_project_retrieval_prompt(&fixture.state, &both, &query, 2, true)
        .await
        .unwrap()
        .expect("context")
        .fit(usize::MAX)
        .unwrap();
    fixture.cleanup().await;
    assert_eq!(one.matches("— scan.png").count(), 1);
    assert_eq!(two.matches("— scan.png").count(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_nearly_full_context_leaves_out_project_sources_not_the_conversation() {
    // The message (4 estimated tokens) and the project instructions (about 37) leave 9 of 50:
    // too few for the project block (about 23), which would fit if the instructions went uncounted.
    let fixture = Fixture::with_memory(false, false, 50).await;
    let source = fixture.source_status(fixture.project_source().await).await;
    assert_eq!(source.processing_status, "ready");
    fixture
        .db
        .execute_unprepared(&format!(
            "UPDATE projects SET instructions = 'Answer in French.' WHERE id = '{}'",
            source.project_id
        ))
        .await
        .expect("project instructions");
    fixture.calls.chat_requests.lock().unwrap().clear();

    let started = chat_in_project(&fixture, source.project_id, None).await;
    let requests = fixture.calls.chat_requests.lock().unwrap().clone();
    fixture.cleanup().await;
    assert!(started);
    assert!(
        requests
            .iter()
            .any(|request| request.contains("Plan a budget")
                && request.contains("Answer in French.")),
        "the answer keeps the message and the project instructions"
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.contains("Relevant project documents"))
    );
}
