// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{
        error::AuthError, permissions::PERMISSION_SSO_PROVIDERS_MANAGE,
        provider_config::OidcProviderConfiguration,
    },
    models::{
        sso_providers,
        users::{self, UserStatus},
    },
    services::{
        authorization::AuthorizationService, oidc_service::ensure_email_domain_allowed,
        sso_validation::normalize_allowed_domains,
    },
    state::{AppState, OidcProviderRuntime},
};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter, QuerySelect,
    TransactionTrait,
};
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum ProviderChange<'a> {
    Remove(Uuid),
    Replace(&'a sso_providers::Model),
}

impl ProviderChange<'_> {
    // The providers whose runtime the change rebuilds: a renamed provider frees its old name.
    fn provider_names(&self, providers: &[sso_providers::Model]) -> Vec<String> {
        let id = match self {
            Self::Remove(id) => *id,
            Self::Replace(updated) => updated.id,
        };
        let mut names = providers
            .iter()
            .filter(|provider| provider.id == id)
            .map(|provider| normalized(&provider.provider))
            .collect::<Vec<_>>();
        if let Self::Replace(updated) = self {
            names.push(normalized(&updated.provider));
        }
        names.sort();
        names.dedup();
        names
    }

    fn apply(&self, providers: &[sso_providers::Model]) -> Vec<sso_providers::Model> {
        match self {
            Self::Remove(id) => providers
                .iter()
                .filter(|provider| provider.id != *id)
                .cloned()
                .collect(),
            Self::Replace(updated) => providers
                .iter()
                .map(|provider| {
                    if provider.id == updated.id {
                        (*updated).clone()
                    } else {
                        provider.clone()
                    }
                })
                .collect(),
        }
    }
}

// Every SSO provider write goes through here: rows locked, then the lockout check, then commit.
pub struct LockedSsoProviders {
    transaction: DatabaseTransaction,
    providers: Vec<sso_providers::Model>,
}

impl LockedSsoProviders {
    pub async fn lock(app_state: &AppState) -> Result<Self, AuthError> {
        // Without the startup load the lockout check would see no sign-in paths and allow anything.
        if !app_state.oidc_providers_loaded {
            eprintln!(
                "SSO provider change refused: providers weren't loaded at startup; restart first"
            );
            return Err(AuthError::ServiceTemporarilyUnavailable);
        }
        let transaction = app_state.database.begin().await.map_err(|error| {
            eprintln!("SSO provider transaction start failed: {error}");
            AuthError::DbTimeout
        })?;
        let providers = sso_providers::Entity::find()
            .lock_exclusive()
            .all(&transaction)
            .await
            .map_err(|error| {
                eprintln!("SSO provider lock failed: {error}");
                AuthError::DbTimeout
            })?;
        Ok(Self {
            transaction,
            providers,
        })
    }

    pub fn find(&self, provider_id: Uuid) -> Option<sso_providers::Model> {
        self.providers
            .iter()
            .find(|provider| provider.id == provider_id)
            .cloned()
    }

    pub fn transaction(&self) -> &DatabaseTransaction {
        &self.transaction
    }

    // The new runtimes are built before the commit, so a provider that can't start (discovery
    // down, bad configuration) is refused and the working client stays. The runtime map stays
    // write-locked from before the commit until the install: the next change can't commit and
    // install first, and sign-ins never see a runtime older than the saved row.
    pub async fn commit(
        self,
        app_state: &AppState,
        change: ProviderChange<'_>,
    ) -> Result<(), AuthError> {
        let runtimes = self.build_runtimes(app_state, change).await?;
        let mut working = app_state.loaded_enabled_oidc_providers().await;
        for (provider, runtime) in &runtimes {
            if runtime.as_ref().is_some_and(|runtime| runtime.is_enabled) {
                working.insert(provider.clone());
            } else {
                working.remove(provider);
            }
        }
        ensure_sso_change_keeps_admin_login(&self.transaction, &self.providers, change, &working)
            .await?;
        let mut installed = app_state.oidc_providers.write().await;
        self.transaction.commit().await.map_err(|error| {
            eprintln!("SSO provider transaction commit failed: {error}");
            AuthError::DbTimeout
        })?;
        installed.apply_change(runtimes);
        Ok(())
    }

    async fn build_runtimes(
        &self,
        app_state: &AppState,
        change: ProviderChange<'_>,
    ) -> Result<Vec<(String, Option<OidcProviderRuntime>)>, AuthError> {
        let mut runtimes = Vec::new();
        for provider in change.provider_names(&self.providers) {
            let row = sso_providers::Entity::find()
                .filter(sso_providers::Column::Provider.eq(&provider))
                .one(&self.transaction)
                .await
                .map_err(|error| {
                    eprintln!("SSO provider reload failed: {error}");
                    AuthError::DbTimeout
                })?;
            let runtime = match row {
                None => None,
                Some(row) => match app_state.build_oidc_provider_runtime(&row).await {
                    Ok(runtime) => Some(runtime),
                    Err(error) if row.is_enabled => {
                        eprintln!("SSO provider change refused: {provider} can't start: {error:?}");
                        return Err(AuthError::ServiceTemporarilyUnavailable);
                    }
                    Err(error) => {
                        eprintln!("Disabled SSO provider {provider} unloaded: {error:?}");
                        None
                    }
                },
            };
            runtimes.push((provider, runtime));
        }
        Ok(runtimes)
    }
}

fn normalized(provider: &str) -> String {
    provider.trim().to_ascii_lowercase()
}

// Refused only if an admin could sign in via a linked identity before and none can after.
// Before counts every enabled provider, so one that failed to load still protects its admins;
// after counts only the providers that work once the change is in.
async fn ensure_sso_change_keeps_admin_login<C: ConnectionTrait>(
    db: &C,
    providers: &[sso_providers::Model],
    change: ProviderChange<'_>,
    working_after: &HashSet<String>,
) -> Result<(), AuthError> {
    let before_paths = sign_in_paths(providers);
    let after_paths = sign_in_paths(&change.apply(providers))
        .into_iter()
        .map(|path| path.carried_over_from(&before_paths))
        .collect::<Vec<_>>();
    if before_paths.iter().all(|path| after_paths.contains(path)) {
        return Ok(());
    }
    let after_paths = after_paths
        .into_iter()
        .filter(|path| working_after.contains(&path.provider))
        .collect::<Vec<_>>();
    let holders = AuthorizationService::new(db)
        .org_wide_permission_holders(PERMISSION_SSO_PROVIDERS_MANAGE)
        .await?;
    let admins = users::Entity::find()
        .filter(users::Column::Id.is_in(holders))
        .filter(users::Column::Status.eq(UserStatus::Active))
        .all(db)
        .await
        .map_err(|error| {
            eprintln!("SSO admin lookup failed: {error}");
            AuthError::DbTimeout
        })?;
    let can_sign_in = |paths: &[SignInPath]| {
        admins
            .iter()
            .any(|admin| paths.iter().any(|path| path.admits(admin)))
    };
    if can_sign_in(&after_paths) || !can_sign_in(&before_paths) {
        Ok(())
    } else {
        Err(AuthError::SsoProviderLockoutPrevented)
    }
}

// Who issues the subject an identity is linked by; a new issuer means new subjects for everyone.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SubjectIssuer {
    // Google's subject is the account ID for every client.
    Google,
    // Microsoft's subject is per application: the proxy's own app (None) or this instance's
    // client. Identities don't record their tenant, so another tenant is another path.
    AzureApp {
        client_id: Option<String>,
        tenant: String,
    },
    Issuer {
        url: String,
        oauth2_subject: Option<(String, String)>,
    },
}

impl SubjectIssuer {
    fn of(provider: &sso_providers::Model) -> Self {
        match provider.provider.trim().to_ascii_lowercase().as_str() {
            "google" => Self::Google,
            "azure" => Self::AzureApp {
                client_id: (!provider.use_grengin_proxy)
                    .then(|| provider.client_id.trim().to_string()),
                tenant: provider
                    .tenant_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|tenant| !tenant.is_empty())
                    .unwrap_or("common")
                    .to_ascii_lowercase(),
            },
            _ => Self::Issuer {
                url: provider.issuer_url.trim().trim_end_matches('/').to_string(),
                oauth2_subject: provider
                    .configuration
                    .clone()
                    .and_then(|value| {
                        serde_json::from_value::<OidcProviderConfiguration>(value).ok()
                    })
                    .and_then(|configuration| configuration.oauth2)
                    .map(|oauth2| (oauth2.profile.url, oauth2.profile.subject)),
            },
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SignInPath {
    provider: String,
    issuer: SubjectIssuer,
    allowed_domains: Vec<String>,
    linked_identities_match: bool,
}

impl SignInPath {
    fn carried_over_from(mut self, before: &[SignInPath]) -> Self {
        self.linked_identities_match = before
            .iter()
            .any(|path| path.provider == self.provider && path.issuer == self.issuer);
        self
    }

    // Mirrors the callback's domain check, using the verification from the admin's last sign-in.
    fn admits(&self, user: &users::Model) -> bool {
        if !self.linked_identities_match {
            return false;
        }
        match user.identity_for(&self.provider) {
            Some(identity) => {
                let (email, verified) = match identity.email_verified {
                    Some(verified) => (identity.email, verified),
                    // Linked before sign-ins recorded verification; the backfill stored no email.
                    None => match identity.email {
                        Some(email) => (Some(email), true),
                        None => (Some(user.email.clone()), user.email_verified),
                    },
                };
                ensure_email_domain_allowed(email.as_deref(), verified, &self.allowed_domains)
                    .is_ok()
            }
            None => self.allowed_domains.is_empty() && self.legacy_subject(user),
        }
    }

    fn legacy_subject(&self, user: &users::Model) -> bool {
        match self.provider.as_str() {
            "google" => user.google_id.is_some(),
            "azure" => user.azure_id.is_some(),
            _ => false,
        }
    }
}

fn sign_in_paths(providers: &[sso_providers::Model]) -> Vec<SignInPath> {
    providers
        .iter()
        .filter(|provider| provider.is_enabled)
        .map(|provider| SignInPath {
            provider: normalized(&provider.provider),
            issuer: SubjectIssuer::of(provider),
            allowed_domains: normalize_allowed_domains(&provider.allowed_domains),
            linked_identities_match: true,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        ProviderChange, SignInPath, SubjectIssuer, ensure_sso_change_keeps_admin_login,
        sign_in_paths,
    };
    use crate::{
        auth::error::AuthError,
        models::{sso_providers, users},
    };
    use chrono::Utc;
    use std::collections::HashSet;
    use uuid::Uuid;

    #[test]
    fn only_enabled_providers_are_sign_in_paths() {
        let google = sso_providers::Model {
            allowed_domains: vec![" @Acme.com".to_string()],
            ..provider_model("Google", true)
        };
        let providers = [
            google,
            provider_model("azure", true),
            provider_model("okta", false),
        ];
        assert_eq!(
            sign_in_paths(&providers)
                .into_iter()
                .map(|path| path.provider)
                .collect::<Vec<_>>(),
            ["google", "azure"],
            "okta is disabled"
        );
        assert_eq!(
            sign_in_paths(&providers)[0],
            SignInPath {
                provider: "google".to_string(),
                issuer: SubjectIssuer::Google,
                allowed_domains: vec!["acme.com".to_string()],
                linked_identities_match: true,
            }
        );
    }

    #[test]
    fn an_admin_signs_in_only_where_their_identity_passes_the_domains() {
        let path = |domains: &[&str]| SignInPath {
            provider: "azure".to_string(),
            issuer: SubjectIssuer::AzureApp {
                client_id: Some("azure-client".to_string()),
                tenant: "common".to_string(),
            },
            allowed_domains: domains.iter().map(|domain| domain.to_string()).collect(),
            linked_identities_match: true,
        };
        let linked =
            |identity: serde_json::Value| user_with(serde_json::json!({ "azure": identity }));
        let corp = linked(serde_json::json!({ "subject": "a-1", "email": "admin@corp.com" }));
        assert!(path(&[]).admits(&corp));
        assert!(path(&["corp.com"]).admits(&corp));
        assert!(!path(&["other.com"]).admits(&corp));

        let unverified = linked(serde_json::json!({
            "subject": "a-1", "email": "admin@corp.com", "emailVerified": false
        }));
        assert!(path(&[]).admits(&unverified));
        assert!(
            !path(&["corp.com"]).admits(&unverified),
            "the provider didn't verify the email at the last sign-in, and the callback needs it"
        );

        let without_email = linked(serde_json::json!({ "subject": "a-1", "emailVerified": true }));
        assert!(path(&[]).admits(&without_email));
        assert!(
            !path(&["corp.com"]).admits(&without_email),
            "the callback rejects a missing email when domains are set"
        );

        let backfilled = users::Model {
            email: "admin@corp.com".to_string(),
            ..linked(serde_json::json!({ "subject": "a-1" }))
        };
        assert!(
            path(&["corp.com"]).admits(&backfilled),
            "an identity linked before sign-ins stored an email falls back to the account's"
        );
        assert!(!path(&["other.com"]).admits(&backfilled));

        let google_only = user_with(serde_json::json!({ "google": { "subject": "g-1" } }));
        assert!(!path(&[]).admits(&google_only));

        let legacy = users::Model {
            azure_id: Some("a-1".to_string()),
            ..user_with(serde_json::Value::Null)
        };
        assert!(path(&[]).admits(&legacy));
        assert!(
            !path(&["corp.com"]).admits(&legacy),
            "a legacy id has no email to check"
        );
    }

    #[test]
    fn linked_identities_stop_counting_only_when_the_subject_issuer_changes() {
        let carried = |before: sso_providers::Model, after: sso_providers::Model| {
            let before = sign_in_paths(&[before]);
            sign_in_paths(&[after])
                .into_iter()
                .map(|path| path.carried_over_from(&before).linked_identities_match)
                .collect::<Vec<_>>()
        };
        let azure = provider_model("azure", true);
        let proxy = sso_providers::Model {
            use_grengin_proxy: true,
            client_id: "managed-by-grengin-proxy".to_string(),
            ..azure.clone()
        };
        assert_eq!(
            carried(azure.clone(), proxy.clone()),
            [false],
            "Azure issues a new subject for the proxy's app"
        );
        let azure_other_app = sso_providers::Model {
            client_id: "other-client".to_string(),
            ..azure.clone()
        };
        assert_eq!(carried(azure.clone(), azure_other_app), [false]);
        let azure_own_tenant = sso_providers::Model {
            tenant_id: Some("11111111-2222-3333-4444-555555555555".to_string()),
            ..azure.clone()
        };
        assert_eq!(
            carried(azure.clone(), azure_own_tenant.clone()),
            [false],
            "an admin from another tenant can't sign in through this one, and identities don't record theirs"
        );
        let same_tenant_other_case = sso_providers::Model {
            tenant_id: Some(" 11111111-2222-3333-4444-555555555555 ".to_uppercase()),
            ..azure.clone()
        };
        assert_eq!(carried(azure_own_tenant, same_tenant_other_case), [true]);
        let azure_common = sso_providers::Model {
            tenant_id: Some("Common".to_string()),
            ..azure.clone()
        };
        assert_eq!(
            carried(azure.clone(), azure_common),
            [true],
            "no tenant is common"
        );
        let proxy_tenant = sso_providers::Model {
            tenant_id: Some("organizations".to_string()),
            ..proxy.clone()
        };
        assert_eq!(carried(proxy, proxy_tenant), [false]);

        let google = provider_model("google", true);
        let google_proxy = sso_providers::Model {
            use_grengin_proxy: true,
            client_id: "managed-by-grengin-proxy".to_string(),
            ..google.clone()
        };
        assert_eq!(carried(google, google_proxy), [true]);

        let okta = provider_model("okta", true);
        let okta_new_client = sso_providers::Model {
            client_id: "rotated-client".to_string(),
            ..okta.clone()
        };
        assert_eq!(
            carried(okta.clone(), okta_new_client),
            [true],
            "OIDC subjects are per issuer"
        );
        let okta_trailing_slash = sso_providers::Model {
            issuer_url: "https://identity.example.com/".to_string(),
            ..okta.clone()
        };
        assert_eq!(carried(okta.clone(), okta_trailing_slash), [true]);
        let okta_other_org = sso_providers::Model {
            issuer_url: "https://other-org.example.com".to_string(),
            ..okta
        };
        assert_eq!(
            carried(provider_model("okta", true), okta_other_org),
            [false]
        );

        let github = |subject: &str| sso_providers::Model {
            configuration: Some(serde_json::json!({
                "oauth2": {
                    "authorizationUrl": "https://github.com/login/oauth/authorize",
                    "tokenUrl": "https://github.com/login/oauth/access_token",
                    "profile": { "url": "https://api.github.com/user", "subject": subject },
                    "verifiedEmails": { "url": "https://api.github.com/user/emails", "address": "/email", "verified": "/verified" }
                }
            })),
            ..provider_model("github", true)
        };
        assert_eq!(carried(github("/id"), github("/id")), [true]);
        assert_eq!(carried(github("/id"), github("/login")), [false]);
    }

    #[test]
    fn a_stored_microsoft_pair_is_not_a_working_sign_in_on_a_new_app() {
        let tenant = "11111111-2222-4333-8444-555555555555";
        let old = sso_providers::Model {
            client_id: "old-app".into(),
            tenant_id: Some(tenant.into()),
            ..provider_model("azure", true)
        };
        let new = sso_providers::Model {
            client_id: "new-app".into(),
            ..old.clone()
        };
        let admin = user_with(serde_json::json!({ "azure": {
            "subject": "old-subject",
            "tenantId": tenant,
            "objectId": "66666666-7777-4888-8999-aaaaaaaaaaaa"
        }}));
        let before = sign_in_paths(&[old]);
        assert!(before[0].admits(&admin));
        assert!(
            !sign_in_paths(&[new])
                .pop()
                .unwrap()
                .carried_over_from(&before)
                .admits(&admin)
        );
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_provider_change_needs_an_admin_who_can_still_sign_in() {
        use crate::{auth::permissions::ROLE_SUPER_ADMIN, models::roles};
        use sea_orm::{ColumnTrait, ConnectionTrait, Database, EntityTrait, QueryFilter};

        let url = std::env::var("GRENGIN_SECURITY_TEST_DATABASE_URL").expect("test database URL");
        assert!(
            url.contains("/grengin_security_test"),
            "refusing a non-test database"
        );
        let db = Database::connect(&url).await.expect("test database");
        let super_admin = roles::Entity::find()
            .filter(roles::Column::Name.eq(ROLE_SUPER_ADMIN))
            .one(&db)
            .await
            .unwrap()
            .expect("seeded Super Admin role");
        let suffix = Uuid::new_v4().simple().to_string();
        let first = format!("first{suffix}");
        let second = format!("second{suffix}");
        let [admin, member, admin_role] = std::array::from_fn(|_| Uuid::new_v4());
        db.execute_unprepared(&format!(
            r#"INSERT INTO users (id, status, email, "emailVerified", "mfaEnabled", "createdAt", "updatedAt", "lastLoginAt", identities)
                 VALUES ('{admin}', 'active', 'admin-{admin}@example.invalid', true, false, now(), now(), now(),
                         '{{"{first}": {{"subject": "admin", "email": "admin@corp.example", "emailVerified": true}}}}'),
                        ('{member}', 'active', 'member-{member}@example.invalid', true, false, now(), now(), now(),
                         '{{"{second}": {{"subject": "member", "email": "member@corp.example", "emailVerified": true}}}}');
               INSERT INTO user_role_assignments (id, "userId", "roleId", "scopeDepartmentId", "assignedBy", "createdAt", "updatedAt")
                 VALUES ('{admin_role}', '{admin}', '{role}', NULL, '{admin}', now(), now());"#,
            role = super_admin.id
        ))
        .await
        .expect("fixture rows");

        let first_provider = provider_model(&first, true);
        let second_provider = provider_model(&second, true);
        let providers = [first_provider.clone(), second_provider.clone()];
        let both_loaded = loaded(&[&first, &second]);
        let disabled = |provider: &sso_providers::Model| sso_providers::Model {
            is_enabled: false,
            ..provider.clone()
        };
        let restricted = |provider: &sso_providers::Model, domain: &str| sso_providers::Model {
            allowed_domains: vec![domain.to_string()],
            ..provider.clone()
        };
        let refused = |result: Result<(), AuthError>| {
            matches!(result, Err(AuthError::SsoProviderLockoutPrevented))
        };

        let first_off = disabled(&first_provider);
        assert!(
            refused(
                ensure_sso_change_keeps_admin_login(
                    &db,
                    &providers,
                    ProviderChange::Replace(&first_off),
                    &both_loaded
                )
                .await
            ),
            "the only admin has no identity on the other provider; a member's doesn't count"
        );
        assert!(refused(
            ensure_sso_change_keeps_admin_login(
                &db,
                &providers,
                ProviderChange::Remove(first_provider.id),
                &both_loaded
            )
            .await
        ));
        let first_elsewhere = restricted(&first_provider, "elsewhere.example");
        assert!(
            refused(
                ensure_sso_change_keeps_admin_login(
                    &db,
                    &providers,
                    ProviderChange::Replace(&first_elsewhere),
                    &both_loaded
                )
                .await
            ),
            "the admin's email no longer passes the provider's domains"
        );
        let first_other_issuer = sso_providers::Model {
            issuer_url: "https://another-realm.example.com".to_string(),
            ..first_provider.clone()
        };
        assert!(
            refused(
                ensure_sso_change_keeps_admin_login(
                    &db,
                    &providers,
                    ProviderChange::Replace(&first_other_issuer),
                    &both_loaded
                )
                .await
            ),
            "identities linked through the old issuer don't match the new one"
        );
        let first_new_client = sso_providers::Model {
            client_id: "another-client".to_string(),
            ..first_provider.clone()
        };
        assert!(
            ensure_sso_change_keeps_admin_login(
                &db,
                &providers,
                ProviderChange::Replace(&first_new_client),
                &both_loaded
            )
            .await
            .is_ok(),
            "the same issuer keeps the same subjects for a new client"
        );
        let first_corp = restricted(&first_provider, "corp.example");
        assert!(
            ensure_sso_change_keeps_admin_login(
                &db,
                &providers,
                ProviderChange::Replace(&first_corp),
                &both_loaded
            )
            .await
            .is_ok()
        );
        let second_off = disabled(&second_provider);
        assert!(
            ensure_sso_change_keeps_admin_login(
                &db,
                &providers,
                ProviderChange::Replace(&second_off),
                &both_loaded
            )
            .await
            .is_ok()
        );

        assert!(
            refused(
                ensure_sso_change_keeps_admin_login(
                    &db,
                    &providers,
                    ProviderChange::Replace(&first_off),
                    &loaded(&[&second])
                )
                .await
            ),
            "a provider that failed to load is still the admin's way in once it works again"
        );

        db.execute_unprepared(&format!(
            r#"UPDATE users SET identities = identities || '{{"{second}": {{"subject": "admin"}}}}' WHERE id = '{admin}'"#
        ))
        .await
        .unwrap();
        assert!(
            ensure_sso_change_keeps_admin_login(
                &db,
                &providers,
                ProviderChange::Replace(&first_off),
                &both_loaded
            )
            .await
            .is_ok()
        );
        assert!(
            refused(
                ensure_sso_change_keeps_admin_login(
                    &db,
                    &providers,
                    ProviderChange::Replace(&first_off),
                    &loaded(&[&first])
                )
                .await
            ),
            "the other provider failed to load"
        );
        assert!(
            refused(
                ensure_sso_change_keeps_admin_login(
                    &db,
                    &providers,
                    ProviderChange::Replace(&first_off),
                    &loaded(&[])
                )
                .await
            ),
            "nothing loaded is no reason to allow everything"
        );
        let second_renamed = sso_providers::Model {
            name: "Renamed".to_string(),
            ..second_provider.clone()
        };
        assert!(
            ensure_sso_change_keeps_admin_login(
                &db,
                &providers,
                ProviderChange::Replace(&second_renamed),
                &loaded(&[])
            )
            .await
            .is_ok(),
            "a change that keeps every sign-in path needs no admin check"
        );

        db.execute_unprepared(&format!(
            r#"UPDATE users SET status = 'suspended' WHERE id = '{admin}'"#
        ))
        .await
        .unwrap();
        assert!(
            ensure_sso_change_keeps_admin_login(
                &db,
                &providers,
                ProviderChange::Remove(first_provider.id),
                &loaded(&[&first])
            )
            .await
            .is_ok(),
            "no admin could sign in before the change, so there is nothing to protect"
        );

        db.execute_unprepared(&format!(
            r#"DELETE FROM user_role_assignments WHERE id = '{admin_role}';
               DELETE FROM users WHERE id IN ('{admin}', '{member}');"#
        ))
        .await
        .unwrap();
    }

    fn user_with(identities: serde_json::Value) -> users::Model {
        let now = Utc::now();
        users::Model {
            id: Uuid::new_v4(),
            status: users::UserStatus::Active,
            picture: None,
            email: "admin@example.com".to_string(),
            email_verified: true,
            name: None,
            password: None,
            google_id: None,
            azure_id: None,
            mfa_enabled: false,
            mfa_secret: None,
            created_at: now,
            updated_at: now,
            last_login_at: now,
            password_changed_at: None,
            hd: None,
            department_id: None,
            is_independent: false,
            effective_permissions: None,
            metadata: None,
            identities: (!identities.is_null()).then_some(identities),
        }
    }

    fn loaded(providers: &[&str]) -> HashSet<String> {
        providers
            .iter()
            .map(|provider| provider.to_string())
            .collect()
    }

    fn provider_model(provider: &str, is_enabled: bool) -> sso_providers::Model {
        let now = Utc::now();
        sso_providers::Model {
            id: Uuid::new_v4(),
            provider: provider.to_string(),
            name: provider.to_string(),
            tenant_id: None,
            client_id: "client-id".to_string(),
            client_secret: "encrypted-secret".to_string(),
            issuer_url: "https://identity.example.com".to_string(),
            redirect_url: format!("https://chat.example.com/auth/{provider}/callback"),
            allowed_domains: Vec::new(),
            is_enabled,
            is_default: false,
            use_grengin_proxy: false,
            jit_provisioning: true,
            configuration: None,
            created_at: now,
            updated_at: now,
            bootstrapped_at: None,
        }
    }
}
