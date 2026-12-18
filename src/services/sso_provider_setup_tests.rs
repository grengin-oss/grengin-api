// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::{Duration, Utc};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use serde_json::json;
use uuid::Uuid;

use crate::{
    auth::error::AuthError,
    dto::admin_sso_providers::{
        DeploymentType, SsoHealthReason, SsoHealthStatus, SsoProvider, SsoProviderGroup,
        SsoProviderStatus,
    },
    models::{sso_provider_health, users},
    services::{
        department_helpers::tests::security_test_settings,
        sso_provider_health::{SignInFailure, record_sign_in},
        sso_provider_setup::{
            callback_url, create_provider, provider_catalog, provider_detail, update_provider,
        },
        test_database::FreshDatabase,
    },
    state::{AppState, SharedState},
};

struct Admins {
    fresh: FreshDatabase,
    state: SharedState,
    owner: Uuid,
    member: Uuid,
}

impl Admins {
    async fn create() -> Self {
        let fresh = FreshDatabase::create().await;
        let mut sql = String::new();
        for (name, role) in [("owner", "Super Admin"), ("member", "User")] {
            sql.push_str(&format!(
                r#"INSERT INTO users (id, status, email, name, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt")
                     VALUES (gen_random_uuid(), 'active', '{name}@example.invalid', '{name}', true, false, now(), now(), now());
                   INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                     SELECT gen_random_uuid(), u.id, r.id, NULL, u.id, now(), now()
                     FROM users u, roles r WHERE u.name = '{name}' AND r.name = '{role}';"#
            ));
        }
        fresh.db.execute_unprepared(&sql).await.expect("fixture");
        let id = |name: &'static str| {
            let db = fresh.db.clone();
            async move {
                users::Entity::find()
                    .filter(users::Column::Name.eq(name))
                    .one(&db)
                    .await
                    .unwrap()
                    .expect("user")
                    .id
            }
        };
        let (owner, member) = (id("owner").await, id("member").await);
        let state = AppState::for_tests(
            fresh.db.clone(),
            security_test_settings("postgres://unused".into()),
        );
        Self {
            fresh,
            state,
            owner,
            member,
        }
    }

    async fn add(&self, body: serde_json::Value) -> Result<SsoProvider, AuthError> {
        create_provider(
            &self.state,
            self.owner,
            serde_json::from_value(body).unwrap(),
        )
        .await
    }

    async fn update(
        &self,
        provider: Uuid,
        body: serde_json::Value,
    ) -> Result<SsoProvider, AuthError> {
        update_provider(
            &self.state,
            self.owner,
            provider,
            serde_json::from_value(body).unwrap(),
        )
        .await
    }
}

fn missing(error: Result<SsoProvider, AuthError>) -> Vec<&'static str> {
    match error {
        Err(AuthError::SsoProviderSetupIncomplete { missing }) => missing,
        other => panic!(
            "expected setup incomplete, got {:?}",
            other.map(|provider| provider.status)
        ),
    }
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_provider_moves_from_draft_to_configured_and_reports_its_health() {
    let admins = Admins::create().await;

    let draft = admins
        .add(json!({"provider": "keycloak", "save_as_draft": true}))
        .await
        .expect("an empty draft saves");
    assert_eq!(draft.status, SsoProviderStatus::Draft);
    assert_eq!(draft.name, "Keycloak");
    assert_eq!(
        draft.missing_fields,
        ["client_id", "client_secret", "issuer_url"]
    );
    assert_eq!(
        draft.redirect_url,
        "http://localhost:8080/auth/keycloak/callback"
    );
    assert!(!draft.is_enabled);
    assert_eq!(draft.health.status, SsoHealthStatus::NeedsAttention);
    assert_eq!(draft.health.reason, Some(SsoHealthReason::SetupIncomplete));
    assert!(draft.use_pkce && draft.link_by_verified_email);

    assert_eq!(
        missing(
            admins
                .add(json!({"provider": "oidc", "client_id": "grengin"}))
                .await
        ),
        ["client_secret", "issuer_url"],
        "without save_as_draft every setup field is required"
    );
    assert_eq!(
        missing(admins.update(draft.id, json!({"is_enabled": true})).await),
        ["client_id", "client_secret", "issuer_url"],
        "a draft can't be enabled"
    );
    for (body, refused) in [
        (
            json!({"save_as_draft": true, "is_enabled": true}),
            "is_enabled",
        ),
        (
            json!({"save_as_draft": true, "use_grengin_proxy": true}),
            "use_grengin_proxy",
        ),
        (
            json!({"save_as_draft": true, "provider": "okta"}),
            "provider",
        ),
        (
            json!({"save_as_draft": true, "use_pkce": false}),
            "use_pkce",
        ),
    ] {
        assert!(
            matches!(
                admins.update(draft.id, body.clone()).await,
                Err(AuthError::InvalidRequest { field }) if field == refused
            ),
            "{body}"
        );
    }

    let expired = Utc::now() - Duration::days(1);
    let configured = admins
        .update(
            draft.id,
            json!({
                "save_as_draft": true,
                "issuer_url": "https://id.example.com/realms/acme/.well-known/openid-configuration",
                "client_id": "grengin",
                "client_secret": "realm-secret",
                "client_secret_expires_at": expired,
                "link_by_verified_email": false,
            }),
        )
        .await
        .expect("draft completed");
    assert_eq!(configured.status, SsoProviderStatus::Configured);
    assert!(configured.missing_fields.is_empty());
    assert_eq!(configured.issuer_url, "https://id.example.com/realms/acme");
    assert!(!configured.link_by_verified_email);
    assert_eq!(
        (configured.health.status, configured.health.reason),
        (
            SsoHealthStatus::Error,
            Some(SsoHealthReason::ClientSecretExpired)
        )
    );

    let moved = admins
        .update(
            draft.id,
            json!({"save_as_draft": true, "issuer_url": "https://other.example.com/realms/acme"}),
        )
        .await
        .expect("issuer moved");
    assert_eq!(
        moved.missing_fields,
        ["client_secret"],
        "a stored secret doesn't follow the provider to a new issuer"
    );
    assert_eq!(moved.client_secret_expires_at, None);

    record_sign_in(
        &admins.fresh.db,
        "keycloak",
        Err(SignInFailure::ClientCredentialsRejected),
    )
    .await;
    let rejected = provider_detail(&admins.state, admins.owner, draft.id)
        .await
        .unwrap();
    assert_eq!(
        (rejected.health.status, rejected.health.reason),
        (
            SsoHealthStatus::Error,
            Some(SsoHealthReason::ClientCredentialsRejected)
        )
    );
    assert!(rejected.health.last_failure_at.is_some());

    let fixed = admins
        .update(
            draft.id,
            json!({"save_as_draft": true, "client_secret": "new-secret"}),
        )
        .await
        .expect("new secret");
    assert_eq!(fixed.status, SsoProviderStatus::Configured);
    assert_eq!(fixed.health.status, SsoHealthStatus::Active);
    assert_eq!(fixed.health.last_failure_at, None, "new credentials reset");

    record_sign_in(&admins.fresh.db, "keycloak", Ok(())).await;
    let recorded = sso_provider_health::Entity::find_by_id(draft.id)
        .one(&admins.fresh.db)
        .await
        .unwrap()
        .expect("health row");
    assert!(recorded.last_success_at.is_some());

    let catalog = provider_catalog(&admins.state, admins.owner).await.unwrap();
    assert_eq!(catalog.deployment_type, DeploymentType::SelfHosted);
    let keycloak = catalog
        .providers
        .iter()
        .find(|entry| entry.provider == "keycloak")
        .unwrap();
    assert_eq!(keycloak.group, SsoProviderGroup::Direct);
    assert_eq!(keycloak.provider_id, Some(draft.id));
    assert!(
        catalog
            .providers
            .iter()
            .any(|entry| entry.provider == "saml" && entry.coming_soon)
    );

    let callback = callback_url(
        &admins.state,
        admins.owner,
        serde_json::from_value(json!({
            "provider": "OIDC",
            "frontend_hosted_url": "https://chat.example.com/admin/settings"
        }))
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        callback.redirect_url,
        "https://chat.example.com/auth/oidc/callback"
    );

    assert!(matches!(
        provider_catalog(&admins.state, admins.member).await,
        Err(AuthError::PermissionDenied)
    ));
    assert!(matches!(
        create_provider(
            &admins.state,
            admins.member,
            serde_json::from_value(json!({"provider": "okta", "save_as_draft": true})).unwrap()
        )
        .await,
        Err(AuthError::PermissionDenied)
    ));

    admins.fresh.remove().await;
}

#[tokio::test]
#[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
async fn a_draft_keeps_what_was_entered_and_fills_in_what_follows_from_it() {
    let admins = Admins::create().await;

    let azure = admins
        .add(json!({"provider": "azure", "save_as_draft": true}))
        .await
        .expect("an azure draft without a tenant");
    assert_eq!(azure.issuer_url, "");
    let tenant = "11111111-2222-3333-4444-555555555555";
    let with_tenant = admins
        .update(
            azure.id,
            json!({"save_as_draft": true, "tenant_id": tenant}),
        )
        .await
        .expect("tenant added");
    assert_eq!(
        with_tenant.issuer_url,
        format!("https://login.microsoftonline.com/{tenant}/v2.0")
    );
    let entered = "https://login.microsoftonline.com/organizations/v2.0";
    admins
        .update(
            azure.id,
            json!({"save_as_draft": true, "issuer_url": entered}),
        )
        .await
        .expect("own issuer");
    let other_tenant = admins
        .update(
            azure.id,
            json!({"save_as_draft": true, "tenant_id": "66666666-7777-8888-9999-000000000000"}),
        )
        .await
        .expect("tenant changed");
    assert_eq!(other_tenant.issuer_url, entered, "an entered issuer stays");

    let callback = "https://api.example.com/auth/apple/callback";
    let apple = admins
        .add(json!({
            "provider": "apple",
            "save_as_draft": true,
            "use_pkce": false,
            "redirect_url": callback,
            "configuration": {
                "scopes": ["openid", "email", "name"],
                "authorizationParams": {"response_mode": "form_post"},
                "pkce": "disabled"
            }
        }))
        .await
        .expect("an apple draft");
    let saved = admins
        .update(
            apple.id,
            json!({"save_as_draft": true, "frontend_hosted_url": "https://chat.example.com"}),
        )
        .await
        .expect("the frontend address doesn't move Apple's callback");
    assert_eq!(saved.redirect_url, callback);

    admins.fresh.remove().await;
}
