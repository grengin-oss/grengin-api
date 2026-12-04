// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{
        encryption::{decrypt_key, encrypt_key},
        error::AuthError,
        provider_config::OidcProviderConfiguration,
        sso_provider::sso_providers_list,
    },
    dto::{admin_sso_providers::SsoProviderTemplate, oauth::AuthProviderSummary},
    models::sso_providers,
    services::sso_validation::normalize_allowed_domains,
    state::SharedState,
};
use chrono::{DateTime, Utc};
use sea_orm::ActiveValue::Set;
use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, IntoActiveModel,
    QueryOrder, TransactionTrait,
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

// A provider whose runtime failed to load (bad discovery, invalid config) is enabled in the
// database but can't sign anyone in, so it doesn't count as another way to log in.
pub fn ensure_provider_disable_keeps_login(
    providers: &[sso_providers::Model],
    provider_id: Uuid,
    loaded_providers: &HashSet<String>,
) -> Result<(), AuthError> {
    let target_is_enabled = providers
        .iter()
        .find(|provider| provider.id == provider_id)
        .is_some_and(|provider| provider.is_enabled);
    let another_provider_signs_in = providers.iter().any(|provider| {
        provider.id != provider_id
            && provider.is_enabled
            && loaded_providers.contains(&provider.provider.trim().to_ascii_lowercase())
    });
    if provider_disable_would_lock_out(target_is_enabled, another_provider_signs_in) {
        Err(AuthError::SsoProviderLockoutPrevented)
    } else {
        Ok(())
    }
}

fn provider_disable_would_lock_out(
    target_is_enabled: bool,
    another_provider_signs_in: bool,
) -> bool {
    target_is_enabled && !another_provider_signs_in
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
// SSO settings. To reset a provider to env, delete its row and restart: a missing row is inserted
// from env. An existing row with an empty bootstrappedAt is treated as an upgrade, not a reset.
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
        BootstrapAction, EMPTY_VALUE, GRENGIN_PROXY_CLIENT, ensure_provider_disable_keeps_login,
        provider_disable_would_lock_out, seed_for_template,
    };
    use crate::{
        auth::{encryption::decrypt_key, error::AuthError, sso_provider::sso_providers_list},
        models::sso_providers,
    };
    use chrono::Utc;
    use sea_orm::ActiveValue::Set;
    use std::collections::{HashMap, HashSet};
    use uuid::Uuid;

    const APP_KEY: [u8; 32] = [7; 32];

    #[test]
    fn final_database_enabled_provider_cannot_be_disabled() {
        assert!(provider_disable_would_lock_out(true, false));
        assert!(!provider_disable_would_lock_out(true, true));
        assert!(!provider_disable_would_lock_out(false, false));
    }

    #[test]
    fn database_models_enforce_one_enabled_provider() {
        let loaded = loaded(&["google", "azure"]);
        let google = provider_model("google", true);
        let azure = provider_model("azure", false);
        assert!(matches!(
            ensure_provider_disable_keeps_login(
                &[google.clone(), azure.clone()],
                google.id,
                &loaded
            ),
            Err(AuthError::SsoProviderLockoutPrevented)
        ));

        let enabled_azure = sso_providers::Model {
            is_enabled: true,
            ..azure
        };
        assert!(
            ensure_provider_disable_keeps_login(
                &[google.clone(), enabled_azure],
                google.id,
                &loaded
            )
            .is_ok()
        );
        assert!(ensure_provider_disable_keeps_login(&[google], Uuid::new_v4(), &loaded).is_ok());
    }

    #[test]
    fn provider_that_failed_to_load_does_not_count_as_another_login() {
        let google = provider_model("google", true);
        let broken_azure = provider_model("azure", true);
        assert!(matches!(
            ensure_provider_disable_keeps_login(
                &[google.clone(), broken_azure],
                google.id,
                &loaded(&["google"])
            ),
            Err(AuthError::SsoProviderLockoutPrevented)
        ));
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
