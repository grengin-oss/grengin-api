// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

pub use sea_orm_migration::prelude::*;
mod m20261028_000001_create_connectors;
mod m20261113_000001_grant_it_admin_ai_platform_view;
mod m20261113_000002_add_base_url_override_to_ai_engines;
mod m20261118_000001_record_llm_spend_in_usage_logs;
mod m20261118_000002_oauth2_profile_for_github_sign_in;
mod m20261118_000003_disable_retired_sqlx_mcp_servers;
mod m20261119_000001_create_grengin_service_bindings;
mod m20261119_000002_grengin_engine_consent;
mod m20261203_000001_add_mcp_tool_details;
mod m20261204_000001_add_bootstrapped_at_to_sso_providers;
mod m20261208_000001_grant_chats_share_to_all_roles;
mod m20261211_000001_starter_connectors_for_everyone;
mod m20261211_000002_create_pending_starter_connectors;
mod m20261211_000003_add_notify_to_chat_shares;
mod m20261211_000004_allow_unembedded_project_chunks;
mod m20261215_000001_department_admins_view_connectors;
mod m20261215_000002_add_withdrawn_at_to_mcp_tools;
mod m20261215_000003_record_department_on_usage_logs;
mod m20261216_000001_update_built_in_role_permissions;
mod m20261217_000001_add_sso_provider_setup_and_health;
mod m20261217_000002_create_user_connector_preferences;
mod m20261229_000001_create_mcp_tool_chat_grants;

mod m20250102_000001_add_redirect_url_to_sso_providers;
mod m20250107_000001_create_usage_logs;
mod m20250107_000002_create_usage_summary_daily;
mod m20250201_000001_make_previous_message_id_nullable;
mod m20250201_000002_add_request_id_to_messages;
mod m20251125_000001_create_users;
mod m20251125_000002_create_oauth_sessions;
mod m20251125_000003_create_conversations;
mod m20251125_000004_create_messages;
mod m20251125_000005_create_prompt_templates;
mod m20251211_000005_add_deleted_to_messages;
mod m20251216_000001_create_organizations;
mod m20251216_000002_add_org_id_to_users;
mod m20251218_000001_create_ai_engines;
mod m20251218_000001_create_files;
mod m20251218_000001_drop_users_email_unique;
mod m20251229_000001_create_sso_providers;
mod m20260111_000001_replace_org_with_branding;
mod m20260116_000002_create_departments;
mod m20260116_000003_users_department_id_fk;
mod m20260127_000003_add_department_budget_columns;
mod m20260130_000003_create_analytics;
mod m20260204_000001_add_department_budget_available;
mod m20260209_000001_add_authorization_layer;
mod m20260210_000001_update_permissions_ai_platform_sso;
mod m20260216_000001_mcp_revamp;
mod m20260217_000001_mcp_credentials;
mod m20260217_000002_mcp_url_rename;
mod m20260218_000001_fix_mcp_schema;
mod m20260227_000001_drop_legacy_user_role;
mod m20260227_000002_add_permission_description_key;
mod m20260302_000001_create_mcp_oauth_states;
mod m20260316_000001_create_notifications;
mod m20260323_000001_add_mcp_connections_unique;
mod m20260324_000001_add_mcp_servers_icon;
mod m20260326_000001_create_embedding_configs;
mod m20260326_000002_add_conversation_summaries_and_embeddings;
mod m20260326_000003_fix_embedding_configs_columns;
mod m20260326_000004_fix_rag_column_names;
mod m20260327_000001_mcp_access_refactor;
mod m20260327_000002_drop_legacy_mcp_access;
mod m20260327_000003_add_mcp_access_role_id;
mod m20260407_000001_create_system_prompts;
mod m20260407_000002_add_department_policies;
mod m20260415_000001_role_prompts_role_id;
mod m20260416_000001_create_audit_logs;
mod m20260417_000001_add_audit_logs_view_permission;
mod m20260604_000001_add_system_maintain_permission;
mod m20260608_000001_add_use_grengin_proxy_to_sso_providers;
mod m20260615_000001_add_allow_self_registration_to_sso_providers;
mod m20260630_000001_create_projects;
mod m20260706_000001_create_project_mcp_servers;
mod m20260713_000001_create_skills;
mod m20260713_000002_add_skills_permissions;
mod m20260714_000001_create_artifacts;
mod m20260716_000001_add_user_id_to_skills;
mod m20260716_000002_add_processing_fields_to_project_sources;
mod m20260716_000003_create_project_source_chunks;
mod m20260717_000001_create_skill_knowledge;
mod m20260721_000001_rename_skill_system_role_to_instructions;
mod m20260721_000002_add_image_gen_model_to_ai_engines;
mod m20260724_000001_add_fts_indexes;
mod m20260810_000001_add_plugin_config_to_ai_engines;
mod m20260810_000001_create_provider_plugins;
mod m20260814_000001_reconcile_provider_plugin_storage;
mod m20260816_000001_add_pinned_to_conversations;
mod m20260819_000001_add_identities_to_users;
mod m20260827_000001_add_configuration_to_sso_providers;
mod m20261007_000001_cascade_scoped_role_assignments;
mod m20261007_000002_demote_scoped_super_admin_assignments;
mod m20261008_000001_add_sha256_to_files;
mod m20261013_000001_add_edit_ordering_to_conversations;
mod m20261014_000001_add_message_branches;
mod m20261015_000001_disable_seeded_system_prompts;
mod m20261019_000001_create_chat_shares;

pub struct Migrator;

pub fn migration_head() -> &'static str {
    include_str!("../HEAD").trim()
}

pub async fn applied_migration_head<C>(db: &C) -> Result<Option<String>, DbErr>
where
    C: ConnectionTrait,
{
    use sea_orm_migration::{
        sea_orm::{EntityTrait, QueryOrder},
        seaql_migrations,
    };

    seaql_migrations::Entity::find()
        .order_by_desc(seaql_migrations::Column::Version)
        .one(db)
        .await
        .map(|row| row.map(|migration| migration.version))
}

// Any migration of this build that hasn't run, wherever it sorts: branch builds can skip one.
pub async fn has_unapplied_migrations<C>(db: &C) -> Result<bool, DbErr>
where
    C: ConnectionTrait,
{
    use sea_orm_migration::{sea_orm::EntityTrait, seaql_migrations};

    let applied = seaql_migrations::Entity::find()
        .all(db)
        .await?
        .into_iter()
        .map(|migration| migration.version)
        .collect::<std::collections::HashSet<_>>();
    Ok(Migrator::migrations()
        .iter()
        .any(|migration| !applied.contains(migration.name())))
}

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20251125_000001_create_users::Migration),
            Box::new(m20251125_000002_create_oauth_sessions::Migration),
            Box::new(m20251125_000003_create_conversations::Migration),
            Box::new(m20251125_000004_create_messages::Migration),
            Box::new(m20251125_000005_create_prompt_templates::Migration),
            Box::new(m20250201_000001_make_previous_message_id_nullable::Migration),
            Box::new(m20250201_000002_add_request_id_to_messages::Migration),
            Box::new(m20251211_000005_add_deleted_to_messages::Migration),
            Box::new(m20251216_000001_create_organizations::Migration),
            Box::new(m20251216_000002_add_org_id_to_users::Migration),
            Box::new(m20251218_000001_drop_users_email_unique::Migration),
            Box::new(m20251218_000001_create_ai_engines::Migration),
            Box::new(m20251218_000001_create_files::Migration),
            Box::new(m20251229_000001_create_sso_providers::Migration),
            Box::new(m20250102_000001_add_redirect_url_to_sso_providers::Migration),
            Box::new(m20250107_000001_create_usage_logs::Migration),
            Box::new(m20250107_000002_create_usage_summary_daily::Migration),
            Box::new(m20260111_000001_replace_org_with_branding::Migration),
            Box::new(m20260116_000002_create_departments::Migration),
            Box::new(m20260116_000003_users_department_id_fk::Migration),
            Box::new(m20260127_000003_add_department_budget_columns::Migration),
            Box::new(m20260130_000003_create_analytics::Migration),
            Box::new(m20260204_000001_add_department_budget_available::Migration),
            Box::new(m20260209_000001_add_authorization_layer::Migration),
            Box::new(m20260210_000001_update_permissions_ai_platform_sso::Migration),
            Box::new(m20260216_000001_mcp_revamp::Migration),
            Box::new(m20260217_000001_mcp_credentials::Migration),
            Box::new(m20260217_000002_mcp_url_rename::Migration),
            Box::new(m20260218_000001_fix_mcp_schema::Migration),
            Box::new(m20260227_000001_drop_legacy_user_role::Migration),
            Box::new(m20260227_000002_add_permission_description_key::Migration),
            Box::new(m20260302_000001_create_mcp_oauth_states::Migration),
            Box::new(m20260316_000001_create_notifications::Migration),
            Box::new(m20260323_000001_add_mcp_connections_unique::Migration),
            Box::new(m20260324_000001_add_mcp_servers_icon::Migration),
            Box::new(m20260326_000001_create_embedding_configs::Migration),
            Box::new(m20260326_000002_add_conversation_summaries_and_embeddings::Migration),
            Box::new(m20260326_000003_fix_embedding_configs_columns::Migration),
            Box::new(m20260326_000004_fix_rag_column_names::Migration),
            Box::new(m20260327_000001_mcp_access_refactor::Migration),
            Box::new(m20260327_000002_drop_legacy_mcp_access::Migration),
            Box::new(m20260327_000003_add_mcp_access_role_id::Migration),
            Box::new(m20260407_000001_create_system_prompts::Migration),
            Box::new(m20260407_000002_add_department_policies::Migration),
            Box::new(m20260415_000001_role_prompts_role_id::Migration),
            Box::new(m20260416_000001_create_audit_logs::Migration),
            Box::new(m20260417_000001_add_audit_logs_view_permission::Migration),
            Box::new(m20260604_000001_add_system_maintain_permission::Migration),
            Box::new(m20260608_000001_add_use_grengin_proxy_to_sso_providers::Migration),
            Box::new(m20260615_000001_add_allow_self_registration_to_sso_providers::Migration),
            Box::new(m20260630_000001_create_projects::Migration),
            Box::new(m20260706_000001_create_project_mcp_servers::Migration),
            Box::new(m20260713_000001_create_skills::Migration),
            Box::new(m20260713_000002_add_skills_permissions::Migration),
            Box::new(m20260714_000001_create_artifacts::Migration),
            Box::new(m20260716_000001_add_user_id_to_skills::Migration),
            Box::new(m20260716_000002_add_processing_fields_to_project_sources::Migration),
            Box::new(m20260716_000003_create_project_source_chunks::Migration),
            Box::new(m20260717_000001_create_skill_knowledge::Migration),
            Box::new(m20260721_000001_rename_skill_system_role_to_instructions::Migration),
            Box::new(m20260721_000002_add_image_gen_model_to_ai_engines::Migration),
            Box::new(m20260724_000001_add_fts_indexes::Migration),
            Box::new(m20260810_000001_create_provider_plugins::Migration),
            Box::new(m20260810_000001_add_plugin_config_to_ai_engines::Migration),
            Box::new(m20260814_000001_reconcile_provider_plugin_storage::Migration),
            Box::new(m20260816_000001_add_pinned_to_conversations::Migration),
            Box::new(m20260819_000001_add_identities_to_users::Migration),
            Box::new(m20260827_000001_add_configuration_to_sso_providers::Migration),
            Box::new(m20261007_000001_cascade_scoped_role_assignments::Migration),
            Box::new(m20261007_000002_demote_scoped_super_admin_assignments::Migration),
            Box::new(m20261008_000001_add_sha256_to_files::Migration),
            Box::new(m20261013_000001_add_edit_ordering_to_conversations::Migration),
            Box::new(m20261014_000001_add_message_branches::Migration),
            Box::new(m20261015_000001_disable_seeded_system_prompts::Migration),
            Box::new(m20261019_000001_create_chat_shares::Migration),
            Box::new(m20261028_000001_create_connectors::Migration),
            Box::new(m20261113_000001_grant_it_admin_ai_platform_view::Migration),
            Box::new(m20261113_000002_add_base_url_override_to_ai_engines::Migration),
            Box::new(m20261118_000001_record_llm_spend_in_usage_logs::Migration),
            Box::new(m20261118_000002_oauth2_profile_for_github_sign_in::Migration),
            Box::new(m20261118_000003_disable_retired_sqlx_mcp_servers::Migration),
            Box::new(m20261119_000001_create_grengin_service_bindings::Migration),
            Box::new(m20261119_000002_grengin_engine_consent::Migration),
            Box::new(m20261203_000001_add_mcp_tool_details::Migration),
            Box::new(m20261204_000001_add_bootstrapped_at_to_sso_providers::Migration),
            Box::new(m20261208_000001_grant_chats_share_to_all_roles::Migration),
            Box::new(m20261211_000001_starter_connectors_for_everyone::Migration),
            Box::new(m20261211_000002_create_pending_starter_connectors::Migration),
            Box::new(m20261211_000003_add_notify_to_chat_shares::Migration),
            Box::new(m20261211_000004_allow_unembedded_project_chunks::Migration),
            Box::new(m20261215_000001_department_admins_view_connectors::Migration),
            Box::new(m20261215_000002_add_withdrawn_at_to_mcp_tools::Migration),
            Box::new(m20261215_000003_record_department_on_usage_logs::Migration),
            Box::new(m20261216_000001_update_built_in_role_permissions::Migration),
            Box::new(m20261217_000001_add_sso_provider_setup_and_health::Migration),
            Box::new(m20261217_000002_create_user_connector_preferences::Migration),
            Box::new(m20261229_000001_create_mcp_tool_chat_grants::Migration),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    async fn it_admin_ai_platform_view_grants(
        db: &sea_orm_migration::sea_orm::DatabaseConnection,
    ) -> i64 {
        use sea_orm_migration::sea_orm::{ConnectionTrait, Statement};
        let row = db
            .query_one(Statement::from_string(
                db.get_database_backend(),
                r#"SELECT count(*) AS grants FROM role_permissions rp
                   JOIN roles r ON r.id = rp."roleId"
                   JOIN permissions p ON p.id = rp."permissionId"
                   WHERE r.name = 'IT Admin' AND p.domain = 'ai_platform' AND p.action = 'view'"#,
            ))
            .await
            .unwrap()
            .unwrap();
        row.try_get("", "grants").unwrap()
    }

    #[tokio::test]
    #[ignore = "requires GRENGIN_MIGRATION_TEST_DATABASE_URL pointing at a disposable database"]
    async fn it_admin_views_ai_engines_and_engines_store_a_base_url_override() {
        use sea_orm_migration::sea_orm::{ConnectionTrait, Database, Statement};
        let url = std::env::var("GRENGIN_MIGRATION_TEST_DATABASE_URL").expect("test database");
        let db = Database::connect(url).await.unwrap();
        let column_query = Statement::from_string(
            db.get_database_backend(),
            r#"SELECT "baseUrlOverride" FROM ai_engines LIMIT 0"#,
        );

        Migrator::up(&db, None).await.unwrap();
        assert_eq!(it_admin_ai_platform_view_grants(&db).await, 1);
        db.execute(column_query.clone()).await.unwrap();

        let migrations = Migrator::migrations();
        let feature = migrations
            .iter()
            .position(|migration| {
                migration.name() == "m20261113_000001_grant_it_admin_ai_platform_view"
            })
            .expect("IT Admin grant migration remains registered");
        let steps: u32 = (migrations.len() - feature).try_into().unwrap();
        Migrator::down(&db, Some(steps)).await.unwrap();
        assert_eq!(it_admin_ai_platform_view_grants(&db).await, 0);
        assert!(db.execute(column_query.clone()).await.is_err());

        Migrator::up(&db, None).await.unwrap();
        assert_eq!(it_admin_ai_platform_view_grants(&db).await, 1);
        db.execute(column_query).await.unwrap();
    }

    #[test]
    fn provider_storage_migration_histories_are_preserved() {
        let names = Migrator::migrations()
            .into_iter()
            .map(|migration| migration.name().to_owned())
            .collect::<Vec<_>>();

        assert!(names.contains(&"m20260810_000001_create_provider_plugins".to_owned()));
        assert!(names.contains(&"m20260810_000001_add_plugin_config_to_ai_engines".to_owned()));
        assert_eq!(names.len(), names.iter().collect::<HashSet<_>>().len());
        assert_eq!(names.last().map(String::as_str), Some(migration_head()));
    }
}
