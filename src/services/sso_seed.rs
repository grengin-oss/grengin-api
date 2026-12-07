// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{
        encryption::{decrypt_key, encrypt_key},
        error::AuthError,
        permissions::PERMISSION_SSO_PROVIDERS_MANAGE,
        provider_config::OidcProviderConfiguration,
        sso_provider::sso_providers_list,
    },
    dto::{admin_sso_providers::SsoProviderTemplate, oauth::AuthProviderSummary},
    models::{
        sso_providers,
        users::{self, UserStatus},
    },
    services::{
        authorization::AuthorizationService, oidc_service::ensure_email_domain_allowed,
        sso_validation::normalize_allowed_domains,
    },
    state::SharedState,
};
use chrono::{DateTime, Utc};
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait,
    IntoActiveModel, QueryFilter, QueryOrder, TransactionTrait,
};
use std::collections::HashSet;
use uuid::Uuid;

pub const EMPTY_VALUE: &str = "<empty>";
const GRENGIN_PROXY_CLIENT: &str = "managed-by-grengin-proxy";

pub fn auth_provider_summary(model: sso_providers::Model) -> AuthProviderSummary {
    let configuration = OidcProviderConfiguration::from_value_for_provider(
        model.configuration.as_ref(),
        &model.provider,
    )
    .unwrap_or_default();
    AuthProviderSummary {
        login_path: format!("/auth/{}", model.provider),
        provider: model.provider,
        name: model.name,
        is_enabled: model.is_enabled,
        auto_redirect: configuration.auto_redirect,
    }
}

pub async fn list_effective_auth_providers(
    app_state: &SharedState,
) -> Result<Vec<AuthProviderSummary>, AuthError> {
    let models = sso_providers::Entity::find()
        .order_by_asc(sso_providers::Column::Name)
        .all(&app_state.database)
        .await
        .map_err(|error| {
            eprintln!("configured auth provider lookup failed: {error:?}");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    let mut providers = Vec::with_capacity(models.len());
    for model in models {
        let mut summary = auth_provider_summary(model);
        summary.is_enabled = app_state
            .oidc_provider(&summary.provider)
            .await
            .is_some_and(|runtime| runtime.is_enabled);
        providers.push(summary);
    }

    providers.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(providers)
}

// Compares who could sign in before and after a provider change, so a change that leaves no
// administrator able to sign in (disable, delete, narrower allowed_domains, another client) is
// refused. Only linked identities count: JIT and email linking don't guarantee an admin gets back
// in. A change that can't remove a sign-in path skips the user lookup.
pub enum ProviderChange<'a> {
    Remove(Uuid),
    Replace(&'a sso_providers::Model),
}

impl ProviderChange<'_> {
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

pub async fn ensure_sso_change_keeps_admin_login<C: ConnectionTrait>(
    db: &C,
    providers: &[sso_providers::Model],
    change: ProviderChange<'_>,
    loaded_providers: &HashSet<String>,
) -> Result<(), AuthError> {
    let before_paths = sign_in_paths(providers, loaded_providers);
    let after_paths = sign_in_paths(&change.apply(providers), loaded_providers)
        .into_iter()
        .map(|path| path.carried_over_from(&before_paths))
        .collect::<Vec<_>>();
    if before_paths.iter().all(|path| after_paths.contains(path)) {
        return Ok(());
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct SignInClient {
    use_grengin_proxy: bool,
    client_id: String,
    tenant_id: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct SignInPath {
    provider: String,
    client: SignInClient,
    allowed_domains: Vec<String>,
    linked_identities_match: bool,
}

impl SignInPath {
    // Microsoft and most OIDC providers issue a subject per application, so identities linked
    // through one client don't match sign-ins through another (direct vs proxy, new client ID).
    // Google's subject is the account ID for every client.
    fn carried_over_from(mut self, before: &[SignInPath]) -> Self {
        self.linked_identities_match = self.provider == "google"
            || before
                .iter()
                .any(|path| path.provider == self.provider && path.client == self.client);
        self
    }

    // Matches the callback: the domain check runs on the provider's email before the identity
    // lookup, so a linked identity counts only if its stored email passes allowed_domains.
    fn admits(&self, user: &users::Model) -> bool {
        if !self.linked_identities_match {
            return false;
        }
        match user.identity_for(&self.provider) {
            Some(identity) => {
                ensure_email_domain_allowed(identity.email.as_deref(), true, &self.allowed_domains)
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

fn sign_in_paths(
    providers: &[sso_providers::Model],
    loaded_providers: &HashSet<String>,
) -> Vec<SignInPath> {
    providers
        .iter()
        .filter(|provider| provider.is_enabled)
        .map(|provider| SignInPath {
            provider: provider.provider.trim().to_ascii_lowercase(),
            client: SignInClient {
                use_grengin_proxy: provider.use_grengin_proxy,
                client_id: provider.client_id.clone(),
                tenant_id: provider.tenant_id.clone(),
            },
            allowed_domains: normalize_allowed_domains(&provider.allowed_domains),
            linked_identities_match: true,
        })
        .filter(|path| loaded_providers.contains(&path.provider))
        .collect()
}

struct SsoProviderSeed {
    pub provider: String,
    pub name: String,
    pub tenant_id: Option<String>,
    pub client_id: String,
    pub client_secret: String,
    pub issuer_url: String,
    pub redirect_url: String,
    pub allowed_domains: Vec<String>,
    pub has_credentials: bool,
    pub is_enabled: bool,
    pub use_grengin_proxy: bool,
    pub jit_provisioning: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BootstrapAction {
    Insert,
    ApplySeed,
    AdoptCredentials,
    MarkBootstrapped,
    Skip,
}

type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

const SSO_BOOTSTRAP_LOCK_SQL: &str =
    "SELECT pg_advisory_xact_lock(hashtextextended('grengin-api:sso-bootstrap', 0))";

fn non_empty_env(env: EnvLookup, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        env(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn env_flag(env: EnvLookup, names: &[&str]) -> bool {
    names.iter().any(|name| {
        env(name).is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "y" | "on"
            )
        })
    })
}

fn seed_for_template(template: SsoProviderTemplate, env: EnvLookup) -> SsoProviderSeed {
    let proxy_enabled = env_flag(env, &["SSO_PROXY_AUTO_ENABLE", "SSO_PROXY_ENABLED"]);
    let proxy_jit = env("GRENGIN_PROXY_JIT_PROVISIONING").is_some_and(|value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        )
    });
    let proxy_allowed_domains = normalize_allowed_domains(
        &env("GRENGIN_PROXY_ALLOWED_DOMAINS")
            .unwrap_or_default()
            .split(',')
            .map(str::to_string)
            .collect::<Vec<_>>(),
    );
    let app_redirect_url =
        env("REDIRECT_URL").unwrap_or_else(|| "http://localhost:8080".to_string());
    let redirect_url = format!("{app_redirect_url}/auth/{}/callback", template.provider);
    let proxy_seed =
        |template: SsoProviderTemplate, tenant_id: Option<String>, issuer_url| SsoProviderSeed {
            provider: template.provider,
            name: template.name,
            tenant_id,
            client_id: GRENGIN_PROXY_CLIENT.to_string(),
            client_secret: GRENGIN_PROXY_CLIENT.to_string(),
            issuer_url,
            redirect_url: redirect_url.clone(),
            allowed_domains: proxy_allowed_domains.clone(),
            has_credentials: true,
            is_enabled: true,
            use_grengin_proxy: true,
            jit_provisioning: proxy_jit,
        };
    let direct_seed = |template: SsoProviderTemplate,
                       tenant_id: Option<String>,
                       issuer_url,
                       client_id: Option<String>,
                       client_secret: Option<String>,
                       is_complete: bool| {
        let has_credentials = client_id.is_some() && client_secret.is_some();
        SsoProviderSeed {
            provider: template.provider,
            name: template.name,
            tenant_id,
            client_id: client_id.unwrap_or_else(|| EMPTY_VALUE.to_string()),
            client_secret: client_secret.unwrap_or_else(|| EMPTY_VALUE.to_string()),
            issuer_url,
            redirect_url: redirect_url.clone(),
            allowed_domains: Vec::new(),
            has_credentials,
            is_enabled: has_credentials && is_complete,
            use_grengin_proxy: false,
            jit_provisioning: true,
        }
    };
    match template.provider.as_str() {
        "google" if proxy_enabled => {
            proxy_seed(template, None, "https://accounts.google.com".to_string())
        }
        "google" => direct_seed(
            template,
            None,
            "https://accounts.google.com".to_string(),
            non_empty_env(env, &["GOOGLE_CLIENT_ID", "GOOGLE_CLIENT"]),
            non_empty_env(env, &["GOOGLE_CLIENT_SECRET"]),
            true,
        ),
        "azure" if proxy_enabled => {
            let tenant_id =
                non_empty_env(env, &["GRENGIN_PROXY_AZURE_TENANT_ID", "AZURE_TENANT_ID"])
                    .unwrap_or_else(|| "common".to_string());
            let issuer_url = format!("https://login.microsoftonline.com/{tenant_id}/v2.0");
            proxy_seed(template, Some(tenant_id), issuer_url)
        }
        "azure" => {
            let configured_tenant = non_empty_env(env, &["AZURE_TENANT_ID"]);
            let tenant_id = configured_tenant
                .clone()
                .unwrap_or_else(|| "common".to_string());
            let issuer_url = format!("https://login.microsoftonline.com/{tenant_id}/v2.0");
            direct_seed(
                template,
                Some(tenant_id),
                issuer_url,
                non_empty_env(env, &["AZURE_CLIENT_ID"]),
                non_empty_env(env, &["AZURE_CLIENT_SECRET"]),
                configured_tenant.is_some(),
            )
        }
        _ => SsoProviderSeed {
            provider: template.provider,
            name: template.name,
            tenant_id: template.tenant_id,
            client_id: EMPTY_VALUE.to_string(),
            client_secret: EMPTY_VALUE.to_string(),
            issuer_url: template.issuer_url,
            redirect_url: template.redirect_url,
            allowed_domains: Vec::new(),
            has_credentials: false,
            is_enabled: false,
            use_grengin_proxy: false,
            jit_provisioning: true,
        },
    }
}

fn secret_is_configured(app_key: &[u8; 32], encrypted_secret: &str) -> bool {
    decrypt_key(app_key, encrypted_secret).is_ok_and(|secret| !secret.trim().is_empty())
}

fn placeholder_awaits_env_seed(model: &sso_providers::Model, secret_configured: bool) -> bool {
    let client_id_missing = model.client_id.trim().is_empty() || model.client_id == EMPTY_VALUE;
    let untouched_placeholder = model
        .updated_at
        .signed_duration_since(model.created_at)
        .num_seconds()
        .abs()
        <= 1;
    client_id_missing && !model.is_enabled && untouched_placeholder && !secret_configured
}

impl SsoProviderSeed {
    fn action_for(
        &self,
        row: Option<&sso_providers::Model>,
        secret_configured: bool,
    ) -> BootstrapAction {
        let Some(row) = row else {
            return BootstrapAction::Insert;
        };
        if row.bootstrapped_at.is_some() {
            return BootstrapAction::Skip;
        }
        // Before env became bootstrap-only, a disabled row signed users in with the deployment's
        // env credentials; moving those credentials into the row keeps that login working.
        if !row.is_enabled && self.is_enabled && !self.use_grengin_proxy {
            return BootstrapAction::AdoptCredentials;
        }
        if self.has_credentials && placeholder_awaits_env_seed(row, secret_configured) {
            return BootstrapAction::ApplySeed;
        }
        BootstrapAction::MarkBootstrapped
    }

    fn encrypted_secret(&self, app_key: &[u8; 32]) -> Result<String, String> {
        if !self.has_credentials {
            return Ok(EMPTY_VALUE.to_string());
        }
        encrypt_key(app_key, self.client_secret.as_bytes())
            .map_err(|error| format!("encrypt {} SSO client secret: {error:?}", self.provider))
    }

    fn new_row(
        &self,
        app_key: &[u8; 32],
        now: DateTime<Utc>,
    ) -> Result<sso_providers::ActiveModel, String> {
        Ok(sso_providers::ActiveModel {
            id: Set(Uuid::new_v4()),
            provider: Set(self.provider.clone()),
            name: Set(self.name.clone()),
            tenant_id: Set(self.tenant_id.clone()),
            client_id: Set(self.client_id.clone()),
            client_secret: Set(self.encrypted_secret(app_key)?),
            issuer_url: Set(self.issuer_url.clone()),
            redirect_url: Set(self.redirect_url.clone()),
            allowed_domains: Set(self.allowed_domains.clone()),
            is_enabled: Set(self.is_enabled),
            is_default: Set(false),
            use_grengin_proxy: Set(self.use_grengin_proxy),
            jit_provisioning: Set(self.jit_provisioning),
            configuration: Set(None),
            created_at: Set(now),
            updated_at: Set(now),
            bootstrapped_at: Set(Some(now)),
        })
    }

    fn bootstrap_row(
        &self,
        row: &sso_providers::Model,
        action: BootstrapAction,
        app_key: &[u8; 32],
        now: DateTime<Utc>,
    ) -> Result<sso_providers::ActiveModel, String> {
        let mut active = row.clone().into_active_model();
        if matches!(
            action,
            BootstrapAction::AdoptCredentials | BootstrapAction::ApplySeed
        ) {
            active.tenant_id = Set(self.tenant_id.clone());
            active.client_id = Set(self.client_id.clone());
            active.client_secret = Set(self.encrypted_secret(app_key)?);
            active.issuer_url = Set(self.issuer_url.clone());
            active.redirect_url = Set(self.redirect_url.clone());
            active.use_grengin_proxy = Set(self.use_grengin_proxy);
            active.is_enabled = Set(self.is_enabled);
            active.updated_at = Set(now);
        }
        if action == BootstrapAction::ApplySeed {
            active.name = Set(self.name.clone());
            active.allowed_domains = Set(self.allowed_domains.clone());
            active.jit_provisioning = Set(self.jit_provisioning);
        }
        active.bootstrapped_at = Set(Some(now));
        Ok(active)
    }
}

// Env SSO values are loaded into the database once; afterwards the rows are the only source of
// SSO settings. To recover from a lockout, set the row's isEnabled back to true and restart, which
// keeps its callback, domains, JIT and linking policy. Deleting a Google or Azure row is a full reset:
// it is inserted again from env and admin edits are lost. An existing row with an empty
// bootstrappedAt is treated as an upgrade, not a reset.
pub async fn bootstrap_sso_providers_from_env(
    database: &DatabaseConnection,
    app_key: &[u8; 32],
) -> Result<(), String> {
    let transaction = database
        .begin()
        .await
        .map_err(|error| format!("start SSO bootstrap transaction: {error}"))?;
    // SeaORM has no typed API for PostgreSQL advisory locks.
    transaction
        .execute_unprepared(SSO_BOOTSTRAP_LOCK_SQL)
        .await
        .map_err(|error| format!("lock SSO bootstrap: {error}"))?;
    let rows = sso_providers::Entity::find()
        .all(&transaction)
        .await
        .map_err(|error| format!("load SSO providers for bootstrap: {error}"))?;
    let env = |name: &str| std::env::var(name).ok();
    let now = Utc::now();
    for template in sso_providers_list() {
        let seed = seed_for_template(template, &env);
        let row = rows.iter().find(|row| row.provider == seed.provider);
        let secret_configured =
            row.is_some_and(|row| secret_is_configured(app_key, &row.client_secret));
        let action = seed.action_for(row, secret_configured);
        match (action, row) {
            (BootstrapAction::Insert, _) => {
                seed.new_row(app_key, now)?
                    .insert(&transaction)
                    .await
                    .map_err(|error| format!("insert {} SSO provider: {error}", seed.provider))?;
            }
            (BootstrapAction::Skip, _) | (_, None) => continue,
            (action, Some(row)) => {
                seed.bootstrap_row(row, action, app_key, now)?
                    .update(&transaction)
                    .await
                    .map_err(|error| {
                        format!("bootstrap {} SSO provider: {error}", seed.provider)
                    })?;
            }
        }
        println!("SSO bootstrap: {} {action:?}", seed.provider);
    }
    transaction
        .commit()
        .await
        .map_err(|error| format!("commit SSO bootstrap: {error}"))
}

pub fn grengin_proxy_available_for_provider(provider: &str) -> bool {
    matches!(provider, "google" | "azure")
}

#[cfg(test)]
mod tests {
    use super::{
        BootstrapAction, EMPTY_VALUE, GRENGIN_PROXY_CLIENT, ProviderChange, SignInClient,
        SignInPath, ensure_sso_change_keeps_admin_login, seed_for_template, sign_in_paths,
    };
    use crate::{
        auth::{encryption::decrypt_key, error::AuthError, sso_provider::sso_providers_list},
        models::{sso_providers, users},
    };
    use chrono::Utc;
    use sea_orm::ActiveValue::Set;
    use std::collections::{HashMap, HashSet};
    use uuid::Uuid;

    const APP_KEY: [u8; 32] = [7; 32];

    #[test]
    fn only_enabled_and_loaded_providers_are_sign_in_paths() {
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
            sign_in_paths(&providers, &loaded(&["google", "okta"])),
            vec![SignInPath {
                provider: "google".to_string(),
                client: SignInClient {
                    use_grengin_proxy: false,
                    client_id: "client-id".to_string(),
                    tenant_id: None,
                },
                allowed_domains: vec!["acme.com".to_string()],
                linked_identities_match: true,
            }],
            "azure failed to load and okta is disabled"
        );
    }

    #[test]
    fn an_admin_signs_in_only_where_their_identity_passes_the_domains() {
        let path = |domains: &[&str]| SignInPath {
            provider: "azure".to_string(),
            client: direct_client("azure-client"),
            allowed_domains: domains.iter().map(|domain| domain.to_string()).collect(),
            linked_identities_match: true,
        };
        let linked = |email: serde_json::Value| {
            user_with(serde_json::json!({ "azure": { "subject": "a-1", "email": email } }))
        };
        let corp = linked(serde_json::json!("admin@corp.com"));
        assert!(path(&[]).admits(&corp));
        assert!(path(&["corp.com"]).admits(&corp));
        assert!(!path(&["other.com"]).admits(&corp));

        let without_email = linked(serde_json::Value::Null);
        assert!(path(&[]).admits(&without_email));
        assert!(
            !path(&["corp.com"]).admits(&without_email),
            "the callback rejects a missing email when domains are set"
        );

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
    fn linked_identities_stop_counting_when_the_client_changes_except_for_google() {
        let path = |provider: &str, client: SignInClient| SignInPath {
            provider: provider.to_string(),
            client,
            allowed_domains: Vec::new(),
            linked_identities_match: true,
        };
        let proxy = SignInClient {
            use_grengin_proxy: true,
            client_id: GRENGIN_PROXY_CLIENT.to_string(),
            tenant_id: None,
        };
        let azure_admin = user_with(serde_json::json!({ "azure": { "subject": "a-1" } }));
        let before = [path("azure", direct_client("azure-client"))];

        let unchanged = path("azure", direct_client("azure-client")).carried_over_from(&before);
        assert!(unchanged.admits(&azure_admin));
        let to_proxy = path("azure", proxy.clone()).carried_over_from(&before);
        assert!(
            !to_proxy.admits(&azure_admin),
            "Azure issues a new subject for the proxy's app"
        );
        let new_client = path("azure", direct_client("other-client")).carried_over_from(&before);
        assert!(!new_client.admits(&azure_admin));

        let google_admin = user_with(serde_json::json!({ "google": { "subject": "g-1" } }));
        let google_before = [path("google", direct_client("google-client"))];
        assert!(
            path("google", proxy)
                .carried_over_from(&google_before)
                .admits(&google_admin)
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
                         '{{"{first}": {{"subject": "admin", "email": "admin@corp.example"}}}}'),
                        ('{member}', 'active', 'member-{member}@example.invalid', true, false, now(), now(), now(),
                         '{{"{second}": {{"subject": "member", "email": "member@corp.example"}}}}');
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
        let first_new_client = sso_providers::Model {
            client_id: "another-client".to_string(),
            ..first_provider.clone()
        };
        assert!(
            refused(
                ensure_sso_change_keeps_admin_login(
                    &db,
                    &providers,
                    ProviderChange::Replace(&first_new_client),
                    &both_loaded
                )
                .await
            ),
            "identities linked through the old client don't match the new one"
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

    #[test]
    fn deleting_a_row_resets_it_to_env() {
        let proxy = seed(
            "google",
            &env_of(&[
                ("SSO_PROXY_ENABLED", "true"),
                ("GRENGIN_PROXY_JIT_PROVISIONING", "false"),
                ("GRENGIN_PROXY_ALLOWED_DOMAINS", "acme.com"),
            ]),
        );
        let edited = sso_providers::Model {
            client_id: GRENGIN_PROXY_CLIENT.to_string(),
            allowed_domains: vec!["other.io".to_string()],
            use_grengin_proxy: true,
            updated_at: Utc::now() + chrono::Duration::minutes(5),
            ..provider_model("google", true)
        };
        assert_eq!(
            proxy.action_for(Some(&edited), true),
            BootstrapAction::MarkBootstrapped,
            "clearing bootstrappedAt alone is an upgrade, not a reset"
        );

        assert_eq!(proxy.action_for(None, false), BootstrapAction::Insert);
        let row = proxy.new_row(&APP_KEY, Utc::now()).unwrap();
        assert_eq!(row.allowed_domains, Set(vec!["acme.com".to_string()]));
        assert_eq!(row.jit_provisioning, Set(false));
        assert_eq!(row.is_enabled, Set(true));
        assert!(matches!(row.bootstrapped_at, Set(Some(_))));
    }

    #[test]
    fn direct_env_credentials_seed_enabled_rows() {
        let env = env_of(&[
            ("GOOGLE_CLIENT_ID", "google-client"),
            ("GOOGLE_CLIENT_SECRET", "google-secret"),
            ("AZURE_CLIENT_ID", "azure-client"),
            ("AZURE_CLIENT_SECRET", "azure-secret"),
            ("REDIRECT_URL", "https://chat.example.com"),
        ]);
        let google = seed("google", &env);
        assert!(google.has_credentials && google.is_enabled && !google.use_grengin_proxy);
        assert_eq!(
            google.redirect_url,
            "https://chat.example.com/auth/google/callback"
        );

        let azure = seed("azure", &env);
        assert!(azure.has_credentials);
        assert!(!azure.is_enabled, "Azure needs AZURE_TENANT_ID to sign in");

        let mut with_tenant = env.clone();
        with_tenant.insert("AZURE_TENANT_ID", "tenant-1");
        let azure = seed("azure", &with_tenant);
        assert!(azure.is_enabled);
        assert_eq!(
            azure.issuer_url,
            "https://login.microsoftonline.com/tenant-1/v2.0"
        );

        let empty = seed("google", &HashMap::new());
        assert!(!empty.has_credentials && !empty.is_enabled);
        assert_eq!(empty.client_id, EMPTY_VALUE);
    }

    #[test]
    fn proxy_env_seeds_normalized_policy() {
        let env = env_of(&[
            ("SSO_PROXY_ENABLED", "true"),
            ("GRENGIN_PROXY_JIT_PROVISIONING", "false"),
            ("GRENGIN_PROXY_ALLOWED_DOMAINS", " @Acme.com, beta.io ,,"),
        ]);
        let google = seed("google", &env);
        assert!(google.use_grengin_proxy && google.is_enabled && !google.jit_provisioning);
        assert_eq!(google.client_id, GRENGIN_PROXY_CLIENT);
        assert_eq!(google.allowed_domains, vec!["acme.com", "beta.io"]);
    }

    #[test]
    fn bootstrap_runs_once_per_row() {
        let direct = seed("google", &direct_google_env());
        assert_eq!(direct.action_for(None, false), BootstrapAction::Insert);

        let bootstrapped = sso_providers::Model {
            bootstrapped_at: Some(Utc::now()),
            is_enabled: false,
            ..provider_model("google", false)
        };
        assert_eq!(
            direct.action_for(Some(&bootstrapped), false),
            BootstrapAction::Skip
        );
    }

    #[test]
    fn upgrade_keeps_the_login_that_env_fallback_provided() {
        let direct = seed("google", &direct_google_env());
        let disabled_with_policy = sso_providers::Model {
            allowed_domains: vec!["acme.com".to_string()],
            jit_provisioning: false,
            updated_at: Utc::now() + chrono::Duration::minutes(5),
            ..provider_model("google", false)
        };
        assert_eq!(
            direct.action_for(Some(&disabled_with_policy), true),
            BootstrapAction::AdoptCredentials
        );

        let row = direct
            .bootstrap_row(
                &disabled_with_policy,
                BootstrapAction::AdoptCredentials,
                &APP_KEY,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(row.is_enabled, Set(true));
        assert_eq!(row.client_id, Set("google-client".to_string()));
        assert!(!row.allowed_domains.is_set(), "domains stay as saved");
        assert!(!row.jit_provisioning.is_set(), "JIT stays as saved");
        assert!(matches!(row.bootstrapped_at, Set(Some(_))));
        let Set(secret) = row.client_secret else {
            panic!("secret is set");
        };
        assert_eq!(decrypt_key(&APP_KEY, &secret).unwrap(), "google-secret");

        let enabled = provider_model("google", true);
        assert_eq!(
            direct.action_for(Some(&enabled), true),
            BootstrapAction::MarkBootstrapped
        );
    }

    #[test]
    fn saved_proxy_policy_is_never_overwritten() {
        let proxy = seed(
            "google",
            &env_of(&[
                ("SSO_PROXY_ENABLED", "true"),
                ("GRENGIN_PROXY_JIT_PROVISIONING", "false"),
            ]),
        );
        let configured = sso_providers::Model {
            client_id: GRENGIN_PROXY_CLIENT.to_string(),
            allowed_domains: vec!["acme.com".to_string()],
            use_grengin_proxy: true,
            jit_provisioning: true,
            updated_at: Utc::now() + chrono::Duration::minutes(5),
            ..provider_model("google", true)
        };
        assert_eq!(
            proxy.action_for(Some(&configured), true),
            BootstrapAction::MarkBootstrapped
        );

        let disabled_by_admin = sso_providers::Model {
            is_enabled: false,
            ..configured
        };
        assert_eq!(
            proxy.action_for(Some(&disabled_by_admin), true),
            BootstrapAction::MarkBootstrapped
        );

        let placeholder = sso_providers::Model {
            client_id: EMPTY_VALUE.to_string(),
            ..provider_model("google", false)
        };
        assert_eq!(
            proxy.action_for(Some(&placeholder), false),
            BootstrapAction::ApplySeed
        );
        let row = proxy
            .bootstrap_row(
                &placeholder,
                BootstrapAction::ApplySeed,
                &APP_KEY,
                Utc::now(),
            )
            .unwrap();
        assert_eq!(row.use_grengin_proxy, Set(true));
        assert_eq!(row.jit_provisioning, Set(false));
    }

    #[test]
    fn rows_without_env_credentials_are_only_marked() {
        let empty = seed("google", &HashMap::new());
        let placeholder = sso_providers::Model {
            client_id: EMPTY_VALUE.to_string(),
            ..provider_model("google", false)
        };
        assert_eq!(
            empty.action_for(Some(&placeholder), false),
            BootstrapAction::MarkBootstrapped
        );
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

    fn direct_client(client_id: &str) -> SignInClient {
        SignInClient {
            use_grengin_proxy: false,
            client_id: client_id.to_string(),
            tenant_id: None,
        }
    }

    fn loaded(providers: &[&str]) -> HashSet<String> {
        providers
            .iter()
            .map(|provider| provider.to_string())
            .collect()
    }

    fn direct_google_env() -> HashMap<&'static str, &'static str> {
        env_of(&[
            ("GOOGLE_CLIENT_ID", "google-client"),
            ("GOOGLE_CLIENT_SECRET", "google-secret"),
        ])
    }

    fn env_of(pairs: &[(&'static str, &'static str)]) -> HashMap<&'static str, &'static str> {
        pairs.iter().copied().collect()
    }

    fn seed(provider: &str, env: &HashMap<&'static str, &'static str>) -> super::SsoProviderSeed {
        let template = sso_providers_list()
            .into_iter()
            .find(|template| template.provider == provider)
            .expect("provider template");
        seed_for_template(template, &|name| {
            env.get(name).map(|value| value.to_string())
        })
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
