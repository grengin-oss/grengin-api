// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{encryption::encrypt_key, error::AuthError, provider_config::OidcProviderConfiguration},
    dto::admin_sso_providers::SsoProviderUpdate,
    models::sso_providers,
    services::{
        sso_provider_setup::default_issuer_url,
        sso_seed::{EMPTY_VALUE, GRENGIN_PROXY_CLIENT, grengin_proxy_available_for_provider},
        sso_validation::{
            build_draft_config, config_hash, grengin_proxy_config_hash, has_sensitive_changes,
            leaves_grengin_proxy, normalize_allowed_domains, validate_grengin_proxy,
            validate_validation_token, workspace_redirect_url,
        },
    },
    state::{HIDDEN_SECRET, SharedState},
};
use chrono::Utc;
use reqwest::Url;
use sea_orm::{ActiveValue::Set, IntoActiveModel};
use uuid::Uuid;

const PROXY_AZURE_TENANT: &str = "common";

pub fn client_secret_preview(state: &SharedState, stored: String, manages: bool) -> String {
    let preview = state
        .get_decrypted_api_key_preview(&Some(stored))
        .unwrap_or_else(|| EMPTY_VALUE.to_string());
    if manages || preview == EMPTY_VALUE {
        preview
    } else {
        HIDDEN_SECRET.to_string()
    }
}

pub struct GrenginProxySettings {
    pub redirect_url: String,
    pub tenant_id: Option<String>,
    pub allowed_domains: Vec<String>,
    // A draft saved without an issuer gets the provider's own, or its runtime couldn't start.
    issuer_url: Option<String>,
}

impl GrenginProxySettings {
    pub fn for_provider(
        model: &sso_providers::Model,
        allowed_domains: &[String],
        tenant_id: Option<&str>,
    ) -> Result<Self, AuthError> {
        if !grengin_proxy_available_for_provider(&model.provider) {
            return Err(AuthError::InvalidProvider {
                provider: Some(model.provider.clone()),
            });
        }
        let proxy_redirect_url = workspace_redirect_url(&model.provider);
        let parsed =
            Url::parse(&proxy_redirect_url).map_err(|_| AuthError::InvalidRedirectUri {
                redirect_uri: Some(proxy_redirect_url.clone()),
            })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(AuthError::InvalidRedirectUri {
                redirect_uri: Some(proxy_redirect_url),
            });
        }
        ensure_proxy_tenant(model, tenant_id)?;
        let tenant_id = (model.provider == "azure").then(|| PROXY_AZURE_TENANT.to_string());
        let issuer_url = model
            .issuer_url
            .trim()
            .is_empty()
            .then(|| default_issuer_url(&model.provider, tenant_id.as_deref()))
            .flatten();
        Ok(Self {
            redirect_url: parsed.to_string(),
            tenant_id,
            allowed_domains: normalize_allowed_domains(allowed_domains),
            issuer_url,
        })
    }

    pub fn config_hash(&self, provider: &str) -> String {
        grengin_proxy_config_hash(
            provider,
            self.tenant_id.as_deref(),
            &self.redirect_url,
            &self.allowed_domains,
        )
    }

    pub fn apply(
        self,
        active: &mut sso_providers::ActiveModel,
        app_key: &[u8; 32],
    ) -> Result<(), AuthError> {
        let managed_secret =
            encrypt_key(app_key, GRENGIN_PROXY_CLIENT.as_bytes()).map_err(|error| {
                eprintln!("encryption error: {error:?}");
                AuthError::ServiceTemporarilyUnavailable
            })?;
        active.client_id = Set(GRENGIN_PROXY_CLIENT.to_string());
        active.client_secret = Set(managed_secret);
        active.client_secret_expires_at = Set(None);
        active.redirect_url = Set(self.redirect_url);
        active.allowed_domains = Set(self.allowed_domains);
        active.use_grengin_proxy = Set(true);
        if self.tenant_id.is_some() {
            active.tenant_id = Set(self.tenant_id);
        }
        if let Some(issuer_url) = self.issuer_url {
            active.issuer_url = Set(issuer_url);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyModeChange {
    StayDirect,
    LeaveForDirect,
    Proxy,
    Disable,
}

impl ProxyModeChange {
    pub fn for_update(
        model: &sso_providers::Model,
        req: &SsoProviderUpdate,
    ) -> Result<Self, AuthError> {
        let new_credentials = leaves_grengin_proxy(
            model,
            req.client_id.as_deref(),
            req.client_secret.as_deref(),
        )?;
        if new_credentials {
            return match req.use_grengin_proxy {
                Some(true) => Err(AuthError::InvalidRequest {
                    field: "use_grengin_proxy",
                }),
                _ => Ok(Self::LeaveForDirect),
            };
        }
        match (model.use_grengin_proxy, req.use_grengin_proxy) {
            // Without credentials of its own the provider has nothing to sign in with off the proxy.
            (true, Some(false)) if req.is_enabled == Some(true) => {
                Err(AuthError::InvalidRequest { field: "client_id" })
            }
            (true, Some(false)) => Ok(Self::Disable),
            (true, _) | (false, Some(true)) => Ok(Self::Proxy),
            (false, _) => Ok(Self::StayDirect),
        }
    }
}

pub async fn proxy_update(
    app_state: &SharedState,
    model: sso_providers::Model,
    req: SsoProviderUpdate,
) -> Result<sso_providers::ActiveModel, AuthError> {
    ensure_no_direct_settings(&model, &req)?;
    let provider = model.provider.clone();
    let entering = !model.use_grengin_proxy;
    // Only entering proxy mode sets the managed client and callback; an ordinary edit keeps the
    // stored callback, which can differ from today's REDIRECT_URL and is what sign-in uses.
    let settings = if entering {
        Some(GrenginProxySettings::for_provider(
            &model,
            req.allowed_domains
                .as_deref()
                .unwrap_or(&model.allowed_domains),
            req.tenant_id.as_deref(),
        )?)
    } else {
        ensure_proxy_tenant(&model, req.tenant_id.as_deref())?;
        None
    };
    let is_enabled = req.is_enabled.unwrap_or(entering || model.is_enabled);
    if is_enabled && (entering || !model.is_enabled) {
        ensure_grengin_proxy_reachable(app_state).await?;
    }
    let mut active = model.into_active_model();
    match settings {
        Some(settings) => settings.apply(&mut active, &app_state.settings.auth.app_key)?,
        None => {
            if let Some(allowed_domains) = req.allowed_domains {
                active.allowed_domains = Set(normalize_allowed_domains(&allowed_domains));
            }
        }
    }
    active.is_enabled = Set(is_enabled);
    set_sign_in_options(&mut active, &provider, req.configuration)?;
    apply_common_fields(&mut active, req.name, req.jit_provisioning);
    Ok(active)
}

pub fn disable_proxy_update(
    model: sso_providers::Model,
    req: SsoProviderUpdate,
) -> Result<sso_providers::ActiveModel, AuthError> {
    ensure_no_direct_settings(&model, &req)?;
    let provider = model.provider.clone();
    let mut active = model.into_active_model();
    set_sign_in_options(&mut active, &provider, req.configuration)?;
    active.client_id = Set(EMPTY_VALUE.to_string());
    active.client_secret = Set(EMPTY_VALUE.to_string());
    active.client_secret_expires_at = Set(None);
    active.is_enabled = Set(false);
    active.use_grengin_proxy = Set(false);
    if let Some(allowed_domains) = req.allowed_domains {
        active.allowed_domains = Set(normalize_allowed_domains(&allowed_domains));
    }
    apply_common_fields(&mut active, req.name, req.jit_provisioning);
    Ok(active)
}

pub fn direct_update(
    app_state: &SharedState,
    user_id: Uuid,
    provider_id: Uuid,
    model: sso_providers::Model,
    req: SsoProviderUpdate,
    change: ProxyModeChange,
) -> Result<sso_providers::ActiveModel, AuthError> {
    let draft = build_draft_config(
        app_state,
        &model,
        req.provider.as_ref(),
        req.tenant_id.as_ref(),
        req.client_id.as_ref(),
        req.client_secret.as_ref(),
        req.issuer_url.as_ref(),
        req.redirect_url.as_ref(),
        req.frontend_hosted_url.as_ref(),
        req.configuration.as_ref(),
    )?;
    let enabling_provider = req.is_enabled == Some(true) && !model.is_enabled;
    if has_sensitive_changes(app_state, &model, &draft) || enabling_provider {
        let validation_token = req
            .validation_token
            .as_deref()
            .ok_or(AuthError::InvalidToken)?;
        validate_validation_token(validation_token, provider_id, user_id, &config_hash(&draft))?;
    }

    let mut active_model = model.into_active_model();
    if change == ProxyModeChange::LeaveForDirect {
        active_model.use_grengin_proxy = Set(false);
    }
    if req.provider.is_some() {
        active_model.provider = Set(draft.provider.clone());
    }
    if let Some(name) = req.name {
        active_model.name = Set(name);
    }
    if let Some(allowed_domains) = req.allowed_domains {
        active_model.allowed_domains = Set(normalize_allowed_domains(&allowed_domains));
    }
    // The saved credentials are the trimmed ones the validation token was issued for.
    if req.client_id.is_some() {
        active_model.client_id = Set(draft.client_id.clone());
    }
    if let Some(is_enabled) = req.is_enabled {
        active_model.is_enabled = Set(is_enabled);
    }
    if req.issuer_url.is_some() {
        active_model.issuer_url = Set(draft.issuer_url.clone());
    }
    if req.redirect_url.is_some() || req.frontend_hosted_url.is_some() {
        active_model.redirect_url = Set(draft.redirect_url.clone());
    }
    if req.tenant_id.is_some() {
        active_model.tenant_id = Set(draft.tenant_id.clone());
    }
    // A stored expiry date belongs to the secret it was entered with.
    match req.client_secret_expires_at {
        Some(expires_at) => active_model.client_secret_expires_at = Set(expires_at),
        None if req.client_secret.is_some() => active_model.client_secret_expires_at = Set(None),
        None => {}
    }
    if req.client_secret.is_some() {
        active_model.client_secret = Set(encrypt_key(
            &app_state.settings.auth.app_key,
            draft.client_secret.as_bytes(),
        )
        .map_err(|e| {
            eprintln!("Sso key encryption error {:?}", e);
            AuthError::DbTimeout
        })?);
    }
    if let Some(jit_provisioning) = req.jit_provisioning {
        active_model.jit_provisioning = Set(jit_provisioning);
    }
    if let Some(configuration) = req.configuration {
        configuration
            .validate_for_provider(&draft.provider)
            .map_err(|_| AuthError::InvalidProvider {
                provider: Some(draft.provider.clone()),
            })?;
        active_model.configuration = Set(Some(
            serde_json::to_value(configuration)
                .map_err(|_| AuthError::InvalidCallbackParameters)?,
        ));
    }
    active_model.updated_at = Set(Utc::now());
    Ok(active_model)
}

fn apply_common_fields(
    active: &mut sso_providers::ActiveModel,
    name: Option<String>,
    jit_provisioning: Option<bool>,
) {
    if let Some(name) = name {
        active.name = Set(name);
    }
    if let Some(jit_provisioning) = jit_provisioning {
        active.jit_provisioning = Set(jit_provisioning);
    }
    active.updated_at = Set(Utc::now());
}

async fn ensure_grengin_proxy_reachable(app_state: &SharedState) -> Result<(), AuthError> {
    let (valid, message) = validate_grengin_proxy(app_state).await?;
    if !valid {
        eprintln!("Grengin SSO proxy check failed: {message}");
        return Err(AuthError::ServiceTemporarilyUnavailable);
    }
    Ok(())
}

// The broker signs Azure users in through Microsoft's common endpoint and asserts no tenant, so a
// specific tenant would look like a restriction nothing enforces; an echoed stored value passes.
fn ensure_proxy_tenant(
    model: &sso_providers::Model,
    requested: Option<&str>,
) -> Result<(), AuthError> {
    match requested.map(str::trim).filter(|tenant| !tenant.is_empty()) {
        Some(tenant)
            if !tenant.eq_ignore_ascii_case(PROXY_AZURE_TENANT)
                && Some(tenant) != model.tenant_id.as_deref() =>
        {
            Err(AuthError::InvalidRequest { field: "tenant_id" })
        }
        _ => Ok(()),
    }
}

// Proxy mode owns the endpoints, but whether people link by verified email, and PKCE, stay the
// workspace's choice.
fn changes_more_than_sign_in_options(
    model: &sso_providers::Model,
    configuration: &OidcProviderConfiguration,
) -> bool {
    let Ok(mut stored) = OidcProviderConfiguration::from_value_for_provider(
        model.configuration.as_ref(),
        &model.provider,
    ) else {
        return true;
    };
    stored.pkce = configuration.pkce;
    stored.email_linking = configuration.email_linking.clone();
    stored != *configuration
}

fn set_sign_in_options(
    active: &mut sso_providers::ActiveModel,
    provider: &str,
    configuration: Option<OidcProviderConfiguration>,
) -> Result<(), AuthError> {
    let Some(configuration) = configuration else {
        return Ok(());
    };
    configuration
        .validate_for_provider(provider)
        .map_err(|_| AuthError::InvalidRequest {
            field: "configuration",
        })?;
    active.configuration = Set(Some(serde_json::to_value(configuration).map_err(|_| {
        AuthError::InvalidRequest {
            field: "configuration",
        }
    })?));
    Ok(())
}

// Proxy mode owns the client, issuer and redirect; an echoed current value is not a change.
fn ensure_no_direct_settings(
    model: &sso_providers::Model,
    req: &SsoProviderUpdate,
) -> Result<(), AuthError> {
    let changes = |value: &Option<String>, current: &str| {
        value
            .as_deref()
            .map(str::trim)
            .is_some_and(|value| !value.is_empty() && value != current)
    };
    let field = if changes(&req.client_id, &model.client_id) {
        Some("client_id")
    } else if req
        .client_secret
        .as_deref()
        .is_some_and(|secret| !secret.trim().is_empty())
    {
        Some("client_secret")
    } else if changes(&req.provider, &model.provider) {
        Some("provider")
    } else if changes(&req.issuer_url, &model.issuer_url) {
        Some("issuer_url")
    } else if changes(&req.redirect_url, &model.redirect_url) {
        Some("redirect_url")
    } else if req.frontend_hosted_url.is_some() {
        Some("frontend_hosted_url")
    } else if req
        .configuration
        .as_ref()
        .is_some_and(|configuration| changes_more_than_sign_in_options(model, configuration))
    {
        Some("configuration")
    } else if req.client_secret_expires_at.flatten().is_some() {
        Some("client_secret_expires_at")
    } else {
        None
    };
    match field {
        Some(field) => Err(AuthError::InvalidRequest { field }),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::ActiveValue::Unchanged;
    use serde_json::json;

    fn provider(use_grengin_proxy: bool) -> sso_providers::Model {
        let now = Utc::now();
        sso_providers::Model {
            id: uuid::Uuid::new_v4(),
            provider: "google".to_string(),
            name: "Google".to_string(),
            tenant_id: None,
            client_id: if use_grengin_proxy {
                GRENGIN_PROXY_CLIENT.to_string()
            } else {
                "direct-client".to_string()
            },
            client_secret: "encrypted".to_string(),
            issuer_url: "https://accounts.google.com".to_string(),
            redirect_url: "https://chat.example.com/auth/google/callback".to_string(),
            allowed_domains: Vec::new(),
            is_enabled: true,
            is_default: false,
            use_grengin_proxy,
            jit_provisioning: true,
            configuration: None,
            created_at: now,
            updated_at: now,
            bootstrapped_at: Some(now),
            client_secret_expires_at: None,
        }
    }

    fn update(body: serde_json::Value) -> SsoProviderUpdate {
        serde_json::from_value(body).expect("update body")
    }

    fn change(
        use_grengin_proxy: bool,
        body: serde_json::Value,
    ) -> Result<ProxyModeChange, AuthError> {
        ProxyModeChange::for_update(&provider(use_grengin_proxy), &update(body))
    }

    #[test]
    fn the_toggle_moves_between_modes() {
        assert_eq!(
            change(false, json!({"use_grengin_proxy": true})).unwrap(),
            ProxyModeChange::Proxy
        );
        assert_eq!(
            change(true, json!({"use_grengin_proxy": false})).unwrap(),
            ProxyModeChange::Disable
        );
        assert_eq!(
            change(false, json!({"use_grengin_proxy": false})).unwrap(),
            ProxyModeChange::StayDirect
        );
    }

    #[test]
    fn edits_without_the_toggle_keep_the_current_mode() {
        assert_eq!(
            change(
                true,
                json!({"allowed_domains": ["example.com"], "is_enabled": true})
            )
            .unwrap(),
            ProxyModeChange::Proxy
        );
        assert_eq!(
            change(false, json!({"allowed_domains": ["example.com"]})).unwrap(),
            ProxyModeChange::StayDirect
        );
    }

    #[test]
    fn new_credentials_leave_the_proxy_and_cannot_be_combined_with_it() {
        let credentials = json!({"client_id": "own-client", "client_secret": "own-secret"});
        assert_eq!(
            change(true, credentials.clone()).unwrap(),
            ProxyModeChange::LeaveForDirect
        );
        let mut with_proxy = credentials;
        with_proxy["use_grengin_proxy"] = json!(true);
        assert!(matches!(
            change(true, with_proxy),
            Err(AuthError::InvalidRequest {
                field: "use_grengin_proxy"
            })
        ));
    }

    #[test]
    fn turning_the_proxy_off_cannot_keep_the_provider_enabled_without_credentials() {
        assert!(matches!(
            change(
                true,
                json!({"use_grengin_proxy": false, "is_enabled": true})
            ),
            Err(AuthError::InvalidRequest { field: "client_id" })
        ));
    }

    #[test]
    fn proxy_mode_refuses_direct_settings_but_accepts_echoes() {
        let model = provider(false);
        let echoed = update(json!({
            "use_grengin_proxy": true,
            "client_id": "direct-client",
            "client_secret": "",
            "provider": "google",
        }));
        assert!(ensure_no_direct_settings(&model, &echoed).is_ok());
        for (body, field) in [
            (json!({"client_id": "other"}), "client_id"),
            (json!({"client_secret": "secret"}), "client_secret"),
            (
                json!({"issuer_url": "https://issuer.example.com"}),
                "issuer_url",
            ),
            (
                json!({"frontend_hosted_url": "https://chat.example.com"}),
                "frontend_hosted_url",
            ),
        ] {
            assert!(matches!(
                ensure_no_direct_settings(&model, &update(body)),
                Err(AuthError::InvalidRequest { field: refused }) if refused == field
            ));
        }
    }

    #[test]
    fn proxy_mode_lets_the_workspace_choose_email_linking_but_nothing_else() {
        use crate::auth::provider_config::EmailLinkingMode;
        let model = provider(true);
        let stored = OidcProviderConfiguration::from_value_for_provider(
            model.configuration.as_ref(),
            &model.provider,
        )
        .expect("stored configuration");
        let mut linking = stored.clone();
        linking.email_linking = if stored.email_linking == EmailLinkingMode::Disabled {
            EmailLinkingMode::VerifiedEmail
        } else {
            EmailLinkingMode::Disabled
        };
        let request = update(json!({ "configuration": linking }));
        assert!(ensure_no_direct_settings(&model, &request).is_ok());
        let mut active = model.clone().into_active_model();
        set_sign_in_options(&mut active, &model.provider, request.configuration).expect("saved");
        assert_eq!(
            active.configuration,
            Set(Some(serde_json::to_value(&linking).unwrap()))
        );

        let mut scopes = stored;
        scopes.scopes.push("offline_access".to_string());
        assert!(matches!(
            ensure_no_direct_settings(&model, &update(json!({ "configuration": scopes }))),
            Err(AuthError::InvalidRequest {
                field: "configuration"
            })
        ));
    }

    #[test]
    fn only_google_and_azure_have_proxy_settings() {
        let mut model = provider(false);
        model.provider = "keycloak".to_string();
        assert!(matches!(
            GrenginProxySettings::for_provider(&model, &[], None),
            Err(AuthError::InvalidProvider { .. })
        ));
        model.provider = "azure".to_string();
        let settings =
            GrenginProxySettings::for_provider(&model, &["@Example.com ".to_string()], None)
                .expect("azure settings");
        assert_eq!(settings.tenant_id.as_deref(), Some("common"));
        assert_eq!(settings.allowed_domains, vec!["example.com".to_string()]);
    }

    #[test]
    fn a_draft_without_an_issuer_gets_the_providers_own_on_the_proxy() {
        for (name, issuer) in [
            ("google", "https://accounts.google.com"),
            ("azure", "https://login.microsoftonline.com/common/v2.0"),
        ] {
            let mut model = provider(false);
            model.provider = name.to_string();
            model.issuer_url = String::new();
            let mut active = model.clone().into_active_model();
            GrenginProxySettings::for_provider(&model, &[], None)
                .expect("settings")
                .apply(&mut active, &[7; 32])
                .expect("applied");
            assert_eq!(active.issuer_url, Set(issuer.to_string()));
        }
        let model = provider(false);
        let mut active = model.clone().into_active_model();
        GrenginProxySettings::for_provider(&model, &[], None)
            .expect("settings")
            .apply(&mut active, &[7; 32])
            .expect("applied");
        assert_eq!(active.issuer_url, Unchanged(model.issuer_url));
        assert_eq!(active.client_secret_expires_at, Set(None));
    }

    #[test]
    fn the_proxy_takes_no_azure_tenant() {
        let mut model = provider(false);
        model.provider = "azure".to_string();
        model.tenant_id = Some("contoso-tenant".to_string());
        assert!(matches!(
            GrenginProxySettings::for_provider(&model, &[], Some("fabrikam-tenant")),
            Err(AuthError::InvalidRequest { field: "tenant_id" })
        ));
        for echoed in ["contoso-tenant", "COMMON", " "] {
            let settings = GrenginProxySettings::for_provider(&model, &[], Some(echoed))
                .expect("echoed or common tenant");
            assert_eq!(settings.tenant_id.as_deref(), Some("common"));
        }
    }

    #[test]
    fn disabling_the_proxy_clears_the_managed_client() {
        let active = disable_proxy_update(
            provider(true),
            update(json!({"use_grengin_proxy": false, "jit_provisioning": false})),
        )
        .expect("disable");
        assert_eq!(active.client_id, Set(EMPTY_VALUE.to_string()));
        assert_eq!(active.client_secret_expires_at, Set(None));
        assert_eq!(active.is_enabled, Set(false));
        assert_eq!(active.use_grengin_proxy, Set(false));
        assert_eq!(active.jit_provisioning, Set(false));
    }
}
