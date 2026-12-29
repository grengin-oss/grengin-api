// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::Utc;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QuerySelect,
    Select, sea_query::OnConflict,
};
use uuid::Uuid;

use crate::{
    error::AppError,
    models::{conversation_projects, conversations, messages, projects},
    services::project_helpers::{build_visibility_condition, fetch_member_project_ids},
};

// Conversations are private to their owner; GET /chat/{id} applies the same rule
// and there is no admin or project-member override.
pub fn can_access_conversation(owner_id: Uuid, requester_id: Uuid) -> bool {
    owner_id == requester_id
}

pub async fn find_active_conversation_for_user(
    db: &DatabaseConnection,
    conversation_id: Uuid,
    user_id: Uuid,
) -> Result<conversations::Model, AppError> {
    let conversation = conversations::Entity::find_by_id(conversation_id)
        .filter(conversations::Column::ArchivedAt.is_null())
        .one(db)
        .await
        .map_err(|e| {
            eprintln!("conversation lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::DbNotFound)?;
    if !can_access_conversation(conversation.user_id, user_id) {
        return Err(AppError::DbNotFound);
    }
    Ok(conversation)
}

// A message in someone else's conversation looks the same as one that doesn't exist.
pub async fn ensure_message_owner(
    db: &DatabaseConnection,
    message_id: Uuid,
    user_id: Uuid,
) -> Result<(), AppError> {
    let owner = messages::Entity::find_by_id(message_id)
        .find_also_related(conversations::Entity)
        .one(db)
        .await
        .map_err(|e| {
            eprintln!("message owner lookup error: {e}");
            AppError::DbTimeout
        })?
        .and_then(|(_, conversation)| conversation)
        .ok_or(AppError::ResourceNotFound)?
        .user_id;
    if !can_access_conversation(owner, user_id) {
        return Err(AppError::ResourceNotFound);
    }
    Ok(())
}

pub async fn load_readable_linked_projects(
    db: &DatabaseConnection,
    conversation_id: Uuid,
    user_id: Uuid,
) -> Result<Vec<projects::Model>, AppError> {
    let linked_ids = conversation_projects::Entity::find()
        .select_only()
        .column(conversation_projects::Column::ProjectId)
        .filter(conversation_projects::Column::ConversationId.eq(conversation_id))
        .into_tuple::<Uuid>()
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("linked projects lookup error: {e}");
            AppError::DbTimeout
        })?;
    if linked_ids.is_empty() {
        return Ok(Vec::new());
    }
    let member_project_ids = fetch_member_project_ids(user_id, db)
        .await
        .map_err(|_| AppError::DbTimeout)?;
    readable_projects_query(linked_ids, user_id, member_project_ids)
        .all(db)
        .await
        .map_err(|e| {
            eprintln!("readable linked projects lookup error: {e}");
            AppError::DbTimeout
        })
}

// The same read rule as the linked projects a stream loads. A project the user cannot read is
// reported as missing, so the stream does not reveal that it exists.
pub async fn readable_project(
    db: &DatabaseConnection,
    project_id: Uuid,
    user_id: Uuid,
) -> Result<projects::Model, AppError> {
    let member_project_ids = fetch_member_project_ids(user_id, db)
        .await
        .map_err(|_| AppError::DbTimeout)?;
    readable_projects_query(vec![project_id], user_id, member_project_ids)
        .one(db)
        .await
        .map_err(|e| {
            eprintln!("readable project lookup error: {e}");
            AppError::DbTimeout
        })?
        .ok_or(AppError::ResourceNotFound)
}

// Linking twice is not an error here: a client may send the project with every message.
pub async fn link_project(
    db: &DatabaseConnection,
    conversation_id: Uuid,
    project_id: Uuid,
) -> Result<(), AppError> {
    conversation_projects::Entity::insert(conversation_projects::ActiveModel {
        id: Set(Uuid::new_v4()),
        conversation_id: Set(conversation_id),
        project_id: Set(project_id),
        created_at: Set(Utc::now()),
    })
    .on_conflict(
        OnConflict::columns([
            conversation_projects::Column::ConversationId,
            conversation_projects::Column::ProjectId,
        ])
        .do_nothing()
        .to_owned(),
    )
    .exec_without_returning(db)
    .await
    .map(|_| ())
    .map_err(|e| {
        eprintln!("conversation project link error: {e}");
        AppError::DbTimeout
    })
}

fn readable_projects_query(
    project_ids: Vec<Uuid>,
    user_id: Uuid,
    member_project_ids: Vec<Uuid>,
) -> Select<projects::Entity> {
    projects::Entity::find()
        .filter(projects::Column::Id.is_in(project_ids))
        .filter(build_visibility_condition(user_id, member_project_ids))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{DbBackend, QueryTrait};

    mod linking {
        use super::super::*;
        use crate::{
            models::{projects::ProjectVisibility, users},
            services::test_database::FreshDatabase,
        };
        use sea_orm::{ActiveModelTrait, PaginatorTrait};

        async fn user(db: &DatabaseConnection, email: &str) -> Uuid {
            let now = Utc::now();
            users::ActiveModel {
                id: Set(Uuid::new_v4()),
                status: Set(users::UserStatus::Active),
                picture: Set(None),
                email: Set(email.into()),
                email_verified: Set(true),
                name: Set(None),
                password: Set(None),
                google_id: Set(None),
                azure_id: Set(None),
                mfa_enabled: Set(false),
                mfa_secret: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                last_login_at: Set(now),
                password_changed_at: Set(None),
                hd: Set(None),
                department_id: Set(None),
                is_independent: Set(false),
                effective_permissions: Set(None),
                metadata: Set(None),
                identities: Set(None),
            }
            .insert(db)
            .await
            .unwrap()
            .id
        }

        async fn project(db: &DatabaseConnection, owner: Uuid) -> Uuid {
            let now = Utc::now();
            projects::ActiveModel {
                id: Set(Uuid::new_v4()),
                name: Set("Launch".into()),
                description: Set(None),
                category: Set("general".into()),
                visibility: Set(ProjectVisibility::Private),
                owner_id: Set(owner),
                instructions: Set(Some("Answer in French".into())),
                last_activity_at: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(db)
            .await
            .unwrap()
            .id
        }

        async fn conversation(db: &DatabaseConnection, owner: Uuid) -> Uuid {
            let now = Utc::now();
            conversations::ActiveModel {
                id: Set(Uuid::new_v4()),
                user_id: Set(owner),
                model_provider: Set("openai".into()),
                model_name: Set("gpt-test".into()),
                title: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                last_message_at: Set(None),
                archived_at: Set(None),
                message_count: Set(0),
                total_tokens: Set(0),
                total_cost: Set(Default::default()),
                metadata: Set(None),
                pinned: Set(false),
                edit_requests: Set(0),
                edit_claim: Set(None),
            }
            .insert(db)
            .await
            .unwrap()
            .id
        }

        #[tokio::test]
        #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
        async fn a_stream_links_a_readable_project_once_and_hides_private_ones() {
            let fresh = FreshDatabase::create().await;
            let db = &fresh.db;
            let owner = user(db, "owner@example.com").await;
            let other = user(db, "other@example.com").await;
            let project_id = project(db, owner).await;
            let chat = conversation(db, owner).await;

            assert_eq!(
                readable_project(db, project_id, owner).await.unwrap().id,
                project_id
            );
            assert!(matches!(
                readable_project(db, project_id, other).await,
                Err(AppError::ResourceNotFound)
            ));
            assert!(matches!(
                readable_project(db, Uuid::new_v4(), owner).await,
                Err(AppError::ResourceNotFound)
            ));

            link_project(db, chat, project_id).await.unwrap();
            link_project(db, chat, project_id).await.unwrap();
            assert_eq!(
                conversation_projects::Entity::find()
                    .filter(conversation_projects::Column::ConversationId.eq(chat))
                    .count(db)
                    .await
                    .unwrap(),
                1
            );
            let linked = load_readable_linked_projects(db, chat, owner)
                .await
                .unwrap();
            assert_eq!(linked.len(), 1);
            assert_eq!(linked[0].instructions.as_deref(), Some("Answer in French"));
            fresh.remove().await;
        }
    }

    #[test]
    fn owner_can_access_own_conversation() {
        let owner = Uuid::new_v4();
        assert!(can_access_conversation(owner, owner));
    }

    #[test]
    fn other_user_cannot_access_conversation() {
        assert!(!can_access_conversation(Uuid::new_v4(), Uuid::new_v4()));
    }

    #[test]
    fn nil_requester_cannot_access_conversation() {
        assert!(!can_access_conversation(Uuid::new_v4(), Uuid::nil()));
    }

    #[test]
    fn linked_projects_are_limited_to_projects_the_user_can_read() {
        let user_id = Uuid::new_v4();
        let linked = Uuid::new_v4();
        let membership = Uuid::new_v4();
        let sql = readable_projects_query(vec![linked], user_id, vec![membership])
            .build(DbBackend::Postgres)
            .to_string();

        assert!(sql.contains(&format!("\"projects\".\"id\" IN ('{linked}')")));
        assert!(sql.contains(&format!("\"projects\".\"ownerId\" = '{user_id}'")));
        assert!(sql.contains("\"projects\".\"visibility\" = 'team'"));
        assert!(sql.contains(&format!("\"projects\".\"id\" IN ('{membership}')")));
        assert!(sql.contains(" OR "));
    }

    #[test]
    fn private_linked_projects_without_membership_need_ownership() {
        let user_id = Uuid::new_v4();
        let sql = readable_projects_query(vec![Uuid::new_v4()], user_id, Vec::new())
            .build(DbBackend::Postgres)
            .to_string();

        assert!(sql.contains(&format!("\"projects\".\"ownerId\" = '{user_id}'")));
        assert!(sql.contains("\"projects\".\"visibility\" = 'team'"));
        assert_eq!(sql.matches(" IN (").count(), 1);
    }
}
