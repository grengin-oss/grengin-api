// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use base64::prelude::*;
use chrono::Utc;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, EntityTrait, JoinType, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
    RelationTrait, Statement, TransactionTrait, sea_query::SimpleExpr,
};
use uuid::Uuid;

use crate::{
    config::setting::EmbeddingSettings,
    error::AppError,
    models::{
        files::{self, FileUploadStatus},
        project_source_chunks, project_sources,
        project_sources::ProcessingStatus,
        projects,
    },
    services::{
        child_limits::ChildSlot,
        document_text::{self, DocumentKind},
        file_storage::{FileWrite, StorageCategory, store_file_bytes},
        llm_usage_gate::{TokenCounts, UsagePurpose, UsageSubject, authorize_usage},
        memory_budget::{self, Reservation},
        provider_chat::{generate_provider_response, provider_error_class},
        provider_resolver::resolve_provider,
        rag::{format_pgvector, generate_embeddings},
        task_models::{TaskCapability, select_task_model},
    },
    state::SharedState,
};

// Deleting a file keeps its source and stored text, so every read of that text asks for this.
pub fn source_file_exists() -> SimpleExpr {
    project_sources::Column::FileId.in_subquery(
        files::Entity::find()
            .select_only()
            .column(files::Column::Id)
            .filter(files::Column::Status.eq(FileUploadStatus::Uploaded))
            .into_query(),
    )
}

// An artifact edit gives the source a new file. A job still reading the old one changes nothing
// and gets false.
async fn update_source_status(
    db: &DatabaseConnection,
    source_id: Uuid,
    file_id: Uuid,
    status: ProcessingStatus,
    error: Option<&str>,
) -> Result<bool, AppError> {
    use sea_orm::sea_query::Expr;
    let updated = project_sources::Entity::update_many()
        .col_expr(
            project_sources::Column::ProcessingStatus,
            Expr::value(status.to_string()),
        )
        .col_expr(
            project_sources::Column::ProcessingError,
            Expr::value(error.map(|s| s.to_string())),
        )
        .filter(project_sources::Column::Id.eq(source_id))
        .filter(project_sources::Column::FileId.eq(file_id))
        .exec(db)
        .await
        .map_err(|e| {
            eprintln!("status update error: {e}");
            AppError::DbTimeout
        })?;
    Ok(updated.rows_affected > 0)
}

pub fn chunk_text(text: &str) -> Vec<String> {
    const CHUNK_SIZE: usize = 1200;
    const OVERLAP: usize = 150;

    // Walked by byte position: a list of every char would take four times the text's memory.
    let after = |start: usize, chars: usize| {
        text[start..]
            .char_indices()
            .nth(chars)
            .map_or(text.len(), |(offset, _)| start + offset)
    };
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let end = after(start, CHUNK_SIZE);
        let chunk = text[start..end].trim();
        if !chunk.is_empty() {
            chunks.push(chunk.to_string());
        }
        if end == text.len() {
            break;
        }
        start = after(start, CHUNK_SIZE - OVERLAP);
    }
    chunks
}

fn extract_html_text(bytes: &[u8]) -> String {
    let html = String::from_utf8_lossy(bytes);
    crate::utils::html::extract_text(&html)
}

fn extract_csv_text(bytes: &[u8]) -> String {
    let mut reader = crate::utils::csv::CsvReader::new(bytes).flexible(true);
    let mut lines = Vec::new();
    if let Some(headers) = reader.headers() {
        lines.push(headers.join(", "));
    }
    for record in reader.records() {
        let row = record.join(", ");
        if !row.trim().is_empty() {
            lines.push(row);
        }
    }
    lines.join("\n")
}

// A file sent to a model exists as bytes, base64 and a request body.
const COPIES_OF_A_FILE: u64 = 4;
const QUEUE_LIMIT: Duration = Duration::from_secs(60);

struct Admission {
    _contents: Reservation<'static>,
    reader: Option<ChildSlot<'static>>,
}

// Files wait here, before they are loaded, so a queue of them takes no memory.
async fn admit(file: &files::Model) -> Result<Admission, SourceFailure> {
    let bytes = u64::try_from(file.size).unwrap_or_default();
    let admitted = async {
        let contents = memory_budget::file_contents()
            .reserve(bytes.saturating_mul(COPIES_OF_A_FILE))
            .await;
        let reader = match may_be_document(&file.content_type) {
            true => Some(document_text::slot().await),
            false => None,
        };
        Admission {
            _contents: contents,
            reader,
        }
    };
    tokio::time::timeout(QUEUE_LIMIT, admitted)
        .await
        .map_err(|_| SourceFailure::Busy)
}

fn document_kind(mime: &str) -> Option<DocumentKind> {
    match mime {
        "application/pdf" => Some(DocumentKind::Pdf),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        | "application/vnd.ms-excel"
        | "application/vnd.ms-excel.sheet.macroEnabled.12"
        | "application/vnd.oasis.opendocument.spreadsheet" => Some(DocumentKind::Spreadsheet),
        _ => None,
    }
}

fn is_undeclared(mime: &str) -> bool {
    mime.is_empty() || mime == "application/octet-stream"
}

// An undeclared type is only known once the file is loaded.
fn may_be_document(declared: &str) -> bool {
    is_undeclared(declared) || document_kind(declared).is_some()
}

async fn read_document(kind: DocumentKind, bytes: &[u8], reader: &ChildSlot<'_>) -> Option<String> {
    document_text::extract(kind, bytes, reader)
        .await
        .map(|text| text.trim().to_string())
        .inspect_err(|failure| eprintln!("{kind:?} text extraction failed: {failure:?}"))
        .ok()
}

fn effective_mime(bytes: &[u8], declared: &str) -> String {
    if is_undeclared(declared) {
        if let Some(m) = crate::utils::mime::detect_mime(bytes) {
            return m.to_string();
        }
    }
    declared.to_string()
}

async fn extract_text_via_llm(
    app_state: &SharedState,
    user_id: Uuid,
    bytes: Vec<u8>,
    content_type: &str,
) -> Result<String, AppError> {
    let capability = TaskCapability::for_content_type(content_type);
    let Some(choice) = select_task_model(app_state, user_id, capability).await? else {
        eprintln!(
            "project source extraction skipped: no enabled model with {capability} input is available"
        );
        return Err(AppError::ValidationMissingField {
            field: "extraction_model",
        });
    };
    let provider = resolve_provider(app_state, &choice.provider_key)
        .await
        .map_err(|_| AppError::LlmProviderNotConfigured {
            provider: choice.provider_key.clone(),
        })?;
    let charge = authorize_usage(
        app_state,
        UsageSubject {
            user_id,
            purpose: UsagePurpose::SourceExtraction,
            conversation_id: None,
        },
        provider.as_ref(),
        &choice.provider_key,
        &choice.model,
    )
    .await?;
    let data = BASE64_STANDARD.encode(&bytes);
    drop(bytes);
    let prompt_text = if content_type.starts_with("image/") {
        "Describe the content of this image in detail. If it contains text, extract all the text verbatim. If it's a diagram or chart, describe what it shows."
    } else {
        "Extract and return all the text content from this document. Preserve the structure where possible."
    };

    let content = if content_type.starts_with("image/") {
        llm_plugin::ContentPart::ImageBase64 {
            data,
            media_type: content_type.to_string(),
        }
    } else {
        llm_plugin::ContentPart::File {
            name: "source-document".to_string(),
            data,
            media_type: content_type.to_string(),
        }
    };
    let result = generate_provider_response(
        provider.as_ref(),
        llm_plugin::ChatRequest {
            model: llm_plugin::ModelId::new(choice.model.clone()),
            messages: vec![llm_plugin::ChatMessage {
                role: llm_plugin::ChatRole::User,
                content: vec![
                    content,
                    llm_plugin::ContentPart::Text {
                        text: prompt_text.to_string(),
                    },
                ],
                tool_calls: Vec::new(),
                tool_result: None,
            }],
            temperature: None,
            max_tokens: Some(2048),
            tools: Vec::new(),
            tool_choice: None,
            web_search: false,
            options: serde_json::Value::Null,
        },
    )
    .await
    .map_err(|error| {
        // ResponseMapping means the provider rejected the file (bad format, unsupported
        // content type) — expected for malformed uploads, not worth logging as an error.
        if !matches!(error, llm_plugin::ProviderError::ResponseMapping(_)) {
            eprintln!(
                "LLM text extraction error: {}",
                provider_error_class(&error)
            );
        }
        AppError::LlmProviderNotConfigured {
            provider: choice.provider_key.clone(),
        }
    })?;
    // Text from a call whose spend could not be recorded is not indexed.
    charge
        .record(
            app_state,
            TokenCounts::for_text_reply(
                result.input_tokens,
                result.output_tokens,
                result.estimated_input_tokens,
                &result.text,
            ),
        )
        .await?;

    Ok(result.text)
}

async fn extract_text_from_file(
    app_state: &SharedState,
    user_id: Uuid,
    bytes: Vec<u8>,
    content_type: &str,
    reader: &mut Option<ChildSlot<'static>>,
) -> Result<String, AppError> {
    let mime = effective_mime(&bytes, content_type);
    if let (Some(kind), Some(slot)) = (document_kind(&mime), reader.as_ref()) {
        let text = read_document(kind, &bytes, slot).await;
        return match kind {
            DocumentKind::Spreadsheet => Ok(text.unwrap_or_default()),
            // Below 50 chars is likely a scan-only PDF with no extractable text
            DocumentKind::Pdf => match text.filter(|text| text.len() >= 50) {
                Some(text) => Ok(text),
                None => {
                    // The model can take minutes; other files and code runs use the slot meanwhile.
                    *reader = None;
                    extract_text_via_llm(app_state, user_id, bytes, &mime).await
                }
            },
        };
    }
    let text = match mime.as_str() {
        "text/html" | "application/xhtml+xml" => extract_html_text(&bytes),
        "text/plain" | "text/markdown" | "text/x-markdown" => {
            String::from_utf8_lossy(&bytes).to_string()
        }
        "text/csv" | "application/csv" => extract_csv_text(&bytes),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        | "application/msword"
        | "application/vnd.ms-powerpoint" => {
            extract_text_via_llm(app_state, user_id, bytes, &mime).await?
        }
        m if m.starts_with("image/") => {
            extract_text_via_llm(app_state, user_id, bytes, &mime).await?
        }
        _ => String::from_utf8_lossy(&bytes).to_string(),
    };

    Ok(text)
}

pub async fn delete_source_chunks<C: ConnectionTrait>(
    db: &C,
    source_id: Uuid,
) -> Result<(), AppError> {
    project_source_chunks::Entity::delete_many()
        .filter(project_source_chunks::Column::ProjectSourceId.eq(source_id))
        .exec(db)
        .await
        .map_err(|e| {
            eprintln!("chunk delete error: {e}");
            AppError::DbTimeout
        })?;
    Ok(())
}

// Postgres takes at most 65,535 values in one statement and a chunk uses six.
const CHUNKS_PER_INSERT: usize = 1000;
// Providers also limit how many texts one embedding request may hold.
const CHUNKS_PER_EMBEDDING: u64 = 100;

// Text is stored first and embedded after, so a file is readable without an embedding model.
// The lock holds off an edit until this text is saved; text of a replaced file returns false.
async fn store_chunks(
    db: &DatabaseConnection,
    source_id: Uuid,
    project_id: Uuid,
    file_id: Uuid,
    chunks: &[String],
) -> Result<bool, AppError> {
    let failed = |e: sea_orm::DbErr| {
        eprintln!("chunk insert error: {e}");
        AppError::DbTimeout
    };
    let txn = db.begin().await.map_err(failed)?;
    let current = project_sources::Entity::find_by_id(source_id)
        .filter(project_sources::Column::FileId.eq(file_id))
        .lock_exclusive()
        .one(&txn)
        .await
        .map_err(failed)?;
    if current.is_none() {
        return Ok(false);
    }
    delete_source_chunks(&txn, source_id).await?;
    let now = Utc::now();
    for (batch, texts) in chunks.chunks(CHUNKS_PER_INSERT).enumerate() {
        let first_index = batch * CHUNKS_PER_INSERT;
        let rows = texts
            .iter()
            .enumerate()
            .map(|(i, chunk)| project_source_chunks::ActiveModel {
                id: Set(Uuid::new_v4()),
                project_source_id: Set(source_id),
                project_id: Set(project_id),
                chunk_index: Set((first_index + i) as i32),
                content: Set(chunk.clone()),
                created_at: Set(now),
                // Unset, not Set(None): a NULL bound as text is rejected by the pgvector column.
                ..Default::default()
            });
        project_source_chunks::Entity::insert_many(rows)
            .exec_without_returning(&txn)
            .await
            .map_err(failed)?;
    }
    txn.commit().await.map_err(failed)?;
    Ok(true)
}

// Embeds a source's chunks that the enabled model has not embedded. A failure leaves them
// readable but unsearched; the next backfill retries.
async fn embed_source_chunks(app_state: &SharedState, user_id: Uuid, source_id: Uuid) {
    let Some(config) = app_state
        .settings
        .get_embedding_config()
        .await
        .filter(|config| config.is_enabled)
    else {
        return;
    };
    if let Err(e) = embed_missing_chunks(app_state, &config, user_id, source_id).await {
        eprintln!("source {source_id} embedding skipped: {e:?}");
    }
}

async fn embed_missing_chunks(
    app_state: &SharedState,
    config: &EmbeddingSettings,
    user_id: Uuid,
    source_id: Uuid,
) -> Result<(), AppError> {
    let db = &app_state.database;
    // An upload and a backfill can reach the same file. The second one waits, then finds only
    // what the first one left, so no text is charged twice.
    let _source = app_state.source_embedding_locks.lock(source_id).await;
    let mut embedded_to = -1;
    loop {
        // The change that replaced these settings started a backfill of its own.
        if app_state.settings.get_embedding_config().await.as_ref() != Some(config) {
            return Ok(());
        }
        // Read again for each request: the file can be deleted or replaced while this waits for
        // the lock or for the provider, and its text must not be sent after that.
        // Only these columns: the pgvector column does not decode into the model's String.
        let chunks = project_source_chunks::Entity::find()
            .join(
                JoinType::InnerJoin,
                project_source_chunks::Relation::ProjectSource.def(),
            )
            .filter(source_file_exists())
            .filter(project_source_chunks::Column::ProjectSourceId.eq(source_id))
            .filter(project_source_chunks::Column::ChunkIndex.gt(embedded_to))
            .filter(not_embedded_by(config))
            .order_by_asc(project_source_chunks::Column::ChunkIndex)
            .limit(CHUNKS_PER_EMBEDDING)
            .select_only()
            .column(project_source_chunks::Column::Id)
            .column(project_source_chunks::Column::Content)
            .column(project_source_chunks::Column::ChunkIndex)
            .into_tuple::<(Uuid, String, i32)>()
            .all(db)
            .await
            .map_err(|_| AppError::DbTimeout)?;
        let Some((_, _, last)) = chunks.last() else {
            return Ok(());
        };
        embedded_to = *last;
        embed_chunks(app_state, config, user_id, &chunks).await?;
    }
}

async fn embed_chunks(
    app_state: &SharedState,
    config: &EmbeddingSettings,
    user_id: Uuid,
    chunks: &[(Uuid, String, i32)],
) -> Result<(), AppError> {
    let db = &app_state.database;
    let subject = UsageSubject {
        user_id,
        purpose: UsagePurpose::SourceEmbedding,
        conversation_id: None,
    };
    let texts = chunks
        .iter()
        .map(|(_, content, _)| content.clone())
        .collect();
    let embeddings = generate_embeddings(app_state, config, subject, texts)
        .await?
        .ok_or(AppError::ServiceTemporarilyUnavailable)?;
    for ((chunk_id, ..), embedding) in chunks.iter().zip(embeddings.iter()) {
        // $4::vector cast required — SeaORM has no pgvector type and no crate integration exists.
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            r#"UPDATE "project_source_chunks"
                SET "provider" = $1, "model" = $2, "dimensions" = $3, "embedding" = $4::vector
                WHERE "id" = $5"#,
            vec![
                config.provider.clone().into(),
                config.model.clone().into(),
                config.dimensions.into(),
                format_pgvector(embedding).into(),
                (*chunk_id).into(),
            ],
        ))
        .await
        .map_err(|e| {
            eprintln!("chunk embedding update error: {e}");
            AppError::DbTimeout
        })?;
    }
    Ok(())
}

fn not_embedded_by(config: &EmbeddingSettings) -> Condition {
    Condition::any()
        .add(project_source_chunks::Column::Embedding.is_null())
        .add(project_source_chunks::Column::Provider.ne(config.provider.as_str()))
        .add(project_source_chunks::Column::Model.ne(config.model.as_str()))
        .add(project_source_chunks::Column::Provider.is_null())
        .add(project_source_chunks::Column::Model.is_null())
}

// At startup and when embeddings are switched on: text stored while they were off, or embedded
// by another model, becomes searchable. Each source is charged to its project's owner.
pub fn spawn_pending_chunk_embedding(app_state: SharedState) {
    tokio::spawn(async move { embed_pending_project_sources(&app_state).await });
}

pub(crate) async fn embed_pending_project_sources(app_state: &SharedState) {
    let Some(config) = app_state
        .settings
        .get_embedding_config()
        .await
        .filter(|config| config.is_enabled)
    else {
        return;
    };
    let pending = match project_source_chunks::Entity::find()
        .join(
            JoinType::InnerJoin,
            project_source_chunks::Relation::Project.def(),
        )
        .join(
            JoinType::InnerJoin,
            project_source_chunks::Relation::ProjectSource.def(),
        )
        .filter(source_file_exists())
        .filter(not_embedded_by(&config))
        .select_only()
        .column(project_source_chunks::Column::ProjectSourceId)
        .column(projects::Column::OwnerId)
        .distinct()
        .into_tuple::<(Uuid, Uuid)>()
        .all(&app_state.database)
        .await
    {
        Ok(pending) => pending,
        Err(e) => {
            eprintln!("embedding backfill query failed: {e}");
            return;
        }
    };
    for (source_id, owner) in pending {
        if let Err(e) = embed_missing_chunks(app_state, &config, owner, source_id).await {
            eprintln!("embedding backfill skipped source {source_id}: {e:?}");
        }
    }
}

// What a project member sees on a source that cannot be searched.
enum SourceFailure {
    NoText,
    Deleted,
    Busy,
    Failed(AppError),
}

impl SourceFailure {
    fn message(&self) -> String {
        match self {
            Self::NoText => "No text could be read from this file.".to_string(),
            Self::Deleted => "This file was deleted.".to_string(),
            Self::Busy => {
                "The server is reading too many files right now. Try again in a moment.".to_string()
            }
            Self::Failed(error) => format!("{error:?}"),
        }
    }
}

impl From<AppError> for SourceFailure {
    fn from(error: AppError) -> Self {
        Self::Failed(error)
    }
}

async fn uploaded_file(
    db: &DatabaseConnection,
    file_id: Uuid,
) -> Result<files::Model, SourceFailure> {
    files::Entity::find_by_id(file_id)
        .filter(files::Column::Status.eq(FileUploadStatus::Uploaded))
        .one(db)
        .await
        .map_err(|_| AppError::DbTimeout)?
        .ok_or(SourceFailure::Deleted)
}

pub async fn process_project_source(
    app_state: SharedState,
    user_id: Uuid,
    source_id: Uuid,
    project_id: Uuid,
    file_id: Uuid,
) {
    let db = &app_state.database;

    match update_source_status(db, source_id, file_id, ProcessingStatus::Processing, None).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            eprintln!("processing status update failed: {e:?}");
            return;
        }
    }

    let result: Result<(), SourceFailure> = async {
        let mut admission = admit(&uploaded_file(db, file_id).await?).await?;
        // Read again: it can be deleted while it waits.
        let file = uploaded_file(db, file_id).await?;
        let bytes = crate::services::file_storage::read_model_bytes(
            &app_state.settings.file_storage_root,
            &file,
        )
        .await?;
        let text = extract_text_from_file(
            &app_state,
            user_id,
            bytes,
            &file.content_type,
            &mut admission.reader,
        )
        .await?;
        let chunks = chunk_text(&text);
        if chunks.is_empty() {
            return Err(SourceFailure::NoText);
        }
        let stored = store_chunks(db, source_id, project_id, file_id, &chunks).await?;
        drop((text, chunks, admission));
        if stored {
            embed_source_chunks(&app_state, user_id, source_id).await;
        }
        Ok(())
    }
    .await;

    match result {
        Ok(()) => {
            let _ =
                update_source_status(db, source_id, file_id, ProcessingStatus::Ready, None).await;
        }
        Err(failure) => {
            let _ = update_source_status(
                db,
                source_id,
                file_id,
                ProcessingStatus::Error,
                Some(&failure.message()),
            )
            .await;
        }
    }
}

/// Process the source in the request's execution future.
///
/// This intentionally does not use `tokio::spawn`: Lambda may freeze the
/// execution environment as soon as the response is returned, which could
/// leave a detached indexing task unfinished.
// The response carries the final status, so a source that failed indexing is never shown as
// a successful upload. `source` is returned unchanged if the row cannot be read back.
pub async fn process_source_before_response(
    app_state: SharedState,
    user_id: Uuid,
    source: project_sources::Model,
    file_id: Uuid,
) -> project_sources::Model {
    let db = app_state.database.clone();
    process_project_source(app_state, user_id, source.id, source.project_id, file_id).await;
    match project_sources::Entity::find_by_id(source.id)
        .one(&db)
        .await
    {
        Ok(Some(processed)) => processed,
        _ => source,
    }
}

// New content drops the old text in the same step, so stored text always belongs to the source's
// current file and a waiting job cannot send the replaced version.
pub async fn save_artifact_edit(
    db: &DatabaseConnection,
    edit: project_sources::ActiveModel,
) -> Result<project_sources::Model, AppError> {
    let failed = |e: sea_orm::DbErr| {
        eprintln!("db artifact update error: {e}");
        AppError::DbTimeout
    };
    let replaces_file = edit.file_id.is_set();
    let txn = db.begin().await.map_err(failed)?;
    let updated = edit.update(&txn).await.map_err(failed)?;
    if replaces_file {
        delete_source_chunks(&txn, updated.id).await?;
    }
    txn.commit().await.map_err(failed)?;
    Ok(updated)
}

pub async fn write_artifact_file(
    db: &DatabaseConnection,
    file_storage_root: &std::path::Path,
    user_id: Uuid,
    filename: &str,
    content_type: &str,
    content: &str,
) -> Result<(Uuid, String), AppError> {
    let file_uuid = Uuid::new_v4();
    let saved = store_file_bytes(
        db,
        file_storage_root,
        user_id,
        FileWrite {
            id: file_uuid,
            category: StorageCategory::File,
            name: filename,
            content_type,
            bytes: content.as_bytes(),
            content_sha256: None,
            description: None,
            metadata: None,
        },
    )
    .await?;

    Ok((file_uuid, saved.local_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_that_may_need_the_reader_wait_for_it() {
        for declared in [
            "",
            "application/octet-stream",
            "application/pdf",
            "application/vnd.ms-excel",
        ] {
            assert!(may_be_document(declared), "{declared}");
        }
        for declared in ["text/csv", "image/png", "application/msword"] {
            assert!(!may_be_document(declared), "{declared}");
        }
    }

    #[test]
    fn chunks_overlap_and_never_split_a_character() {
        let text: String = (0..3000)
            .map(|n| if n % 3 == 0 { 'é' } else { 'a' })
            .collect();
        let chars: Vec<char> = text.chars().collect();
        let expected: Vec<String> = [(0, 1200), (1050, 2250), (2100, 3000)]
            .map(|(start, end)| chars[start..end].iter().collect())
            .to_vec();
        assert_eq!(chunk_text(&text), expected);
        assert_eq!(chunk_text(&"a".repeat(1200)).len(), 1);
        assert_eq!(chunk_text("  \n "), Vec::<String>::new());
        assert_eq!(chunk_text(""), Vec::<String>::new());
    }
}
