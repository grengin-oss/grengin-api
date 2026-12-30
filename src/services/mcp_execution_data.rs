// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use uuid::Uuid;

use crate::{
    auth::error::AuthError, dto::mcp::McpExecutionData, error::AppError, models::mcp_executions,
    services::conversation_access::find_active_conversation_for_user,
};

// Private to the person who made the call, for as long as they keep the chat it belongs to. Every
// miss answers the same, so an ID says nothing about other people's calls.
pub async fn own_execution_data(
    db: &DatabaseConnection,
    user_id: Uuid,
    execution_id: Uuid,
) -> Result<McpExecutionData, AuthError> {
    let execution = mcp_executions::Entity::find_by_id(execution_id)
        .filter(mcp_executions::Column::UserId.eq(user_id))
        .one(db)
        .await
        .map_err(|error| {
            eprintln!("mcp execution lookup error: {error}");
            AuthError::DbTimeout
        })?
        .ok_or(AuthError::ResourceNotFound)?;
    let conversation_id = execution
        .conversation_id
        .ok_or(AuthError::ResourceNotFound)?;
    find_active_conversation_for_user(db, conversation_id, user_id)
        .await
        .map_err(|error| match error {
            AppError::DbNotFound => AuthError::ResourceNotFound,
            _ => AuthError::DbTimeout,
        })?;
    Ok(McpExecutionData {
        execution_id: execution.id,
        arguments: execution.arguments,
        // A vendor's error text can quote a credential, so the chat keeps showing its summary.
        result: execution.result.filter(|_| !execution.is_error),
        is_error: execution.is_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::{conversations, users},
        services::test_database::FreshDatabase,
    };
    use chrono::Utc;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};
    use serde_json::json;

    async fn user(db: &DatabaseConnection, email: &str) -> Uuid {
        let now = Utc::now();
        users::ActiveModel {
            id: Set(Uuid::new_v4()),
            status: Set(users::UserStatus::Active),
            email: Set(email.into()),
            email_verified: Set(true),
            mfa_enabled: Set(false),
            created_at: Set(now),
            updated_at: Set(now),
            last_login_at: Set(now),
            is_independent: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
        .id
    }

    async fn conversation(db: &DatabaseConnection, owner: Uuid) -> conversations::Model {
        let now = Utc::now();
        conversations::ActiveModel {
            id: Set(Uuid::new_v4()),
            user_id: Set(owner),
            model_provider: Set("openai".into()),
            model_name: Set("gpt-test".into()),
            created_at: Set(now),
            updated_at: Set(now),
            message_count: Set(0),
            total_tokens: Set(0),
            total_cost: Set(Default::default()),
            pinned: Set(false),
            edit_requests: Set(0),
            ..Default::default()
        }
        .insert(db)
        .await
        .unwrap()
    }

    async fn execution(
        db: &DatabaseConnection,
        caller: Uuid,
        chat: Option<Uuid>,
        is_error: bool,
    ) -> Uuid {
        let now = Utc::now();
        mcp_executions::ActiveModel {
            id: Set(Uuid::new_v4()),
            server_id: Set(Uuid::new_v4()),
            server_name: Set("Gmail".into()),
            tool_name: Set("search_threads".into()),
            conversation_id: Set(chat),
            user_id: Set(Some(caller)),
            user_email: Set(None),
            arguments: Set(Some(json!({"query": "invoice"}))),
            result: Set(Some(
                json!({"content": [{"type": "text", "text": "private"}]}),
            )),
            is_error: Set(is_error),
            duration_ms: Set(Some(5)),
            executed_at: Set(now),
            created_at: Set(now),
        }
        .insert(db)
        .await
        .unwrap()
        .id
    }

    async fn missing(db: &DatabaseConnection, user_id: Uuid, id: Uuid) -> bool {
        matches!(
            own_execution_data(db, user_id, id).await,
            Err(AuthError::ResourceNotFound)
        )
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn only_the_caller_reads_a_call_and_only_while_they_keep_the_chat() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let owner = user(db, "owner@example.com").await;
        let other = user(db, "other@example.com").await;
        let chat = conversation(db, owner).await;
        let call = execution(db, owner, Some(chat.id), false).await;

        let data = own_execution_data(db, owner, call).await.unwrap();
        assert_eq!(data.arguments, Some(json!({"query": "invoice"})));
        assert_eq!(data.result.unwrap()["content"][0]["text"], "private");

        assert!(missing(db, other, call).await);
        assert!(missing(db, owner, Uuid::new_v4()).await);
        let elsewhere = execution(db, other, Some(chat.id), false).await;
        assert!(missing(db, owner, elsewhere).await);
        assert!(missing(db, other, elsewhere).await);
        let without_chat = execution(db, owner, None, false).await;
        assert!(missing(db, owner, without_chat).await);

        let failed = execution(db, owner, Some(chat.id), true).await;
        let data = own_execution_data(db, owner, failed).await.unwrap();
        assert!(data.is_error && data.result.is_none() && data.arguments.is_some());

        let mut archived = chat.into_active_model();
        archived.archived_at = Set(Some(Utc::now()));
        archived.update(db).await.unwrap();
        assert!(missing(db, owner, call).await);
        fresh.remove().await;
    }
}
