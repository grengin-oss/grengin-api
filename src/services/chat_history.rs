// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseBackend, EntityTrait, FromQueryResult, QueryFilter,
    QueryOrder, QuerySelect, QueryTrait, Statement, sea_query::Expr,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    dto::{files::File, prompt::Prompt},
    error::AppError,
    models::messages::{self, ChatRole},
    services::chat_attachments::{encoded_size, note_attachment_over_limit},
};

pub struct RecentMessages {
    pub prompts: Vec<Prompt>,
    pub boundary: Option<DateTime<Utc>>,
}

// A message can hold its files' bytes inside `metadata`. Only their length leaves the database
// here, so an old chat's attachments are measured before any of them is loaded.
const FILES_WITHOUT_BYTES: &str = r#"(
    SELECT jsonb_agg((item.file - 'base64')
               || jsonb_build_object('position', item.position,
                                     'inlineLength', octet_length(item.file->>'base64'))
               ORDER BY item.position)
    FROM jsonb_array_elements(
        CASE WHEN jsonb_typeof("messages"."metadata"->'files') = 'array'
             THEN "messages"."metadata"->'files' ELSE '[]'::jsonb END
    ) WITH ORDINALITY AS item(file, position)
    WHERE jsonb_typeof(item.file) = 'object'
)"#;

#[derive(FromQueryResult)]
struct HistoryRow {
    id: Uuid,
    role: ChatRole,
    message_content: String,
    created_at: DateTime<Utc>,
    files: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct SavedFile {
    #[serde(flatten)]
    file: File,
    position: i64,
    #[serde(rename = "inlineLength")]
    inline_length: Option<u64>,
}

fn history_error(error: sea_orm::DbErr) -> AppError {
    eprintln!("chat history query error: {error}");
    AppError::DbTimeout
}

// `attachment_bytes` limits the files saved inside the messages; the newest ones are kept.
pub async fn load_history<C: ConnectionTrait>(
    db: &C,
    conversation_id: Uuid,
    before: Option<DateTime<Utc>>,
    attachment_bytes: u64,
) -> Result<Vec<Prompt>, AppError> {
    let rows = history_rows(db, conversation_id, before, None).await?;
    into_prompts(db, rows, attachment_bytes).await
}

pub async fn load_recent_prompts<C: ConnectionTrait>(
    db: &C,
    conversation_id: Uuid,
    recent_pairs: usize,
    before: Option<DateTime<Utc>>,
    attachment_bytes: u64,
) -> Result<RecentMessages, AppError> {
    let limit = recent_pairs * 2;
    if limit == 0 {
        return Ok(RecentMessages {
            prompts: Vec::new(),
            boundary: None,
        });
    }
    let rows = history_rows(db, conversation_id, before, Some(limit as u64)).await?;
    let boundary = (rows.len() == limit)
        .then(|| rows.last().map(|row| row.created_at))
        .flatten();
    Ok(RecentMessages {
        prompts: into_prompts(db, rows, attachment_bytes).await?,
        boundary,
    })
}

// Newest first. The most recent messages are those of the user and the assistant only.
async fn history_rows<C: ConnectionTrait>(
    db: &C,
    conversation_id: Uuid,
    before: Option<DateTime<Utc>>,
    most_recent: Option<u64>,
) -> Result<Vec<HistoryRow>, AppError> {
    messages::Entity::find()
        .select_only()
        .column_as(messages::Column::Id, "id")
        .column_as(messages::Column::Role, "role")
        .column_as(messages::Column::MessageContent, "message_content")
        .column_as(messages::Column::CreatedAt, "created_at")
        .column_as(Expr::cust(FILES_WITHOUT_BYTES), "files")
        .filter(messages::Column::ConversationId.eq(conversation_id))
        .filter(messages::Column::Deleted.eq(false))
        .apply_if(before, |query, before| {
            query.filter(messages::Column::CreatedAt.lt(before))
        })
        .apply_if(most_recent, |query, limit| {
            query
                .filter(messages::Column::Role.is_in([ChatRole::User, ChatRole::Assistant]))
                .limit(limit)
        })
        .order_by_desc(messages::Column::CreatedAt)
        .into_model::<HistoryRow>()
        .all(db)
        .await
        .map_err(history_error)
}

async fn into_prompts<C: ConnectionTrait>(
    db: &C,
    newest_first: Vec<HistoryRow>,
    mut left: u64,
) -> Result<Vec<Prompt>, AppError> {
    let mut prompts = Vec::with_capacity(newest_first.len());
    let mut wanted: Vec<(Uuid, i64)> = Vec::new();
    let mut slots: HashMap<(Uuid, i64), (usize, usize)> = HashMap::new();
    for row in newest_first {
        let saved: Vec<SavedFile> = row
            .files
            .and_then(|files| serde_json::from_value(files).ok())
            .unwrap_or_default();
        let mut prompt = Prompt {
            text: row.message_content,
            role: row.role,
            files: Vec::with_capacity(saved.len()),
        };
        for saved in saved {
            if let Some(length) = saved.inline_length {
                let Some(rest) = left.checked_sub(encoded_size(length)) else {
                    note_attachment_over_limit(&mut prompt.text, &saved.file.name);
                    continue;
                };
                left = rest;
                wanted.push((row.id, saved.position));
                slots.insert(
                    (row.id, saved.position),
                    (prompts.len(), prompt.files.len()),
                );
            }
            prompt.files.push(saved.file);
        }
        prompts.push(prompt);
    }
    for (slot, data) in load_inline_files(db, wanted).await? {
        if let Some(&(prompt, file)) = slots.get(&slot) {
            prompts[prompt].files[file].base64 = Some(data);
        }
    }
    prompts.reverse();
    Ok(prompts)
}

#[derive(FromQueryResult)]
struct InlineFileRow {
    id: Uuid,
    position: i64,
    data: String,
}

async fn load_inline_files<C: ConnectionTrait>(
    db: &C,
    wanted: Vec<(Uuid, i64)>,
) -> Result<Vec<((Uuid, i64), String)>, AppError> {
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let (ids, positions): (Vec<Uuid>, Vec<i64>) = wanted.into_iter().unzip();
    // SeaORM can't join on array parameters or read single elements of a JSON array.
    let rows = InlineFileRow::find_by_statement(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        r#"SELECT wanted.id, wanted.position,
                  messages.metadata->'files'->(wanted.position - 1)::int->>'base64' AS data
             FROM unnest($1::uuid[], $2::bigint[]) AS wanted(id, position)
             JOIN messages ON messages.id = wanted.id"#,
        [ids.into(), positions.into()],
    ))
    .all(db)
    .await
    .map_err(history_error)?;
    Ok(rows
        .into_iter()
        .map(|row| ((row.id, row.position), row.data))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_database::FreshDatabase;
    use sea_orm::ActiveModelTrait;

    struct Chat {
        fresh: FreshDatabase,
        id: Uuid,
    }

    impl Chat {
        async fn create() -> Self {
            let fresh = FreshDatabase::create().await;
            let (id, user) = (Uuid::new_v4(), Uuid::new_v4());
            fresh
                .db
                .execute_unprepared(&format!(
                    r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                         VALUES ('{user}', 'active', 'history@example.invalid', true, false, now(), now(), now());
                       INSERT INTO conversations (id, "userId", "modelProvider", "modelName", "createdAt", "updatedAt", "messageCount", "totalTokens", "totalCost")
                         VALUES ('{id}', '{user}', 'acme', 'm', now(), now(), 0, 0, 0);"#
                ))
                .await
                .expect("conversation");
            Self { fresh, id }
        }

        async fn say(&self, minute: u32, text: &str, files: serde_json::Value) {
            let now = Utc::now();
            let at = now - chrono::Duration::minutes(60 - i64::from(minute));
            messages::ActiveModel {
                id: sea_orm::Set(Uuid::new_v4()),
                conversation_id: sea_orm::Set(self.id),
                role: sea_orm::Set(ChatRole::User),
                message_content: sea_orm::Set(text.into()),
                model_provider: sea_orm::Set("acme".into()),
                model_name: sea_orm::Set("m".into()),
                tools_calls: sea_orm::Set(Vec::new()),
                tools_results: sea_orm::Set(Vec::new()),
                created_at: sea_orm::Set(at),
                updated_at: sea_orm::Set(at),
                metadata: sea_orm::Set(Some(serde_json::json!({ "files": files }))),
                deleted: sea_orm::Set(false),
                inactive_branch: sea_orm::Set(false),
                request_tokens: sea_orm::Set(0),
                response_tokens: sea_orm::Set(0),
                total_tokens: sea_orm::Set(0),
                latency: sea_orm::Set(0),
                cost: sea_orm::Set(Default::default()),
                previous_message_id: sea_orm::Set(None),
                request_id: sea_orm::Set(None),
            }
            .insert(&self.fresh.db)
            .await
            .expect("message");
        }
    }

    fn inline(name: &str, data: &str) -> serde_json::Value {
        serde_json::json!({ "id": Uuid::new_v4(), "size": 3, "name": name, "type": "text/plain", "base64": data })
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn old_inline_attachments_past_the_limit_never_leave_the_database() {
        let chat = Chat::create().await;
        let stored = serde_json::json!({ "id": Uuid::new_v4(), "size": 9, "name": "stored.txt", "type": "text/plain" });
        chat.say(1, "oldest", serde_json::json!([inline("old.txt", "b2xk")]))
            .await;
        chat.say(2, "no files", serde_json::Value::Null).await;
        chat.say(
            3,
            "newest",
            serde_json::json!([
                stored,
                inline("new.txt", "bmV3"),
                inline("big.txt", &"A".repeat(400))
            ]),
        )
        .await;

        let rows = history_rows(&chat.fresh.db, chat.id, None, None)
            .await
            .expect("rows");
        assert!(
            rows.iter()
                .filter_map(|row| row.files.as_ref())
                .all(|files| !files.to_string().contains("base64")),
            "the first query brings back lengths, not bytes"
        );

        let prompts = load_history(&chat.fresh.db, chat.id, None, 3)
            .await
            .expect("history");
        let texts: Vec<&str> = prompts.iter().map(|prompt| prompt.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "oldest\n\n[The attachment \"old.txt\" was left out because the chat's attachments are too large.]",
                "no files",
                "newest\n\n[The attachment \"big.txt\" was left out because the chat's attachments are too large.]",
            ]
        );
        assert!(prompts[0].files.is_empty());
        let newest: Vec<(&str, Option<&str>)> = prompts[2]
            .files
            .iter()
            .map(|file| (file.name.as_str(), file.base64.as_deref()))
            .collect();
        assert_eq!(newest, [("stored.txt", None), ("new.txt", Some("bmV3"))]);

        let recent = load_recent_prompts(&chat.fresh.db, chat.id, 1, None, 1000)
            .await
            .expect("recent messages");
        assert_eq!(recent.prompts.len(), 2);
        assert!(recent.boundary.is_some());
        assert_eq!(recent.prompts[1].files.len(), 3);
        chat.fresh.remove().await;
    }
}
