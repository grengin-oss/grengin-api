// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{
        claims::Claiming,
        encryption::decrypt_key,
        error::AuthError,
        oauth2_identity::{OAuth2AdapterError, OAuth2IdentityAdapter},
        provider_config::{
            OidcProviderConfiguration, build_discovered_oidc_client, normalize_issuer_url,
            normalize_provider_slug, validate_issuer_url_for_provider,
            validate_redirect_url_for_provider,
        },
        sso_provider::is_editable,
        sso_proxy::sso_proxy_jwks_url,
    },
    models::sso_providers,
    state::SharedState,
};
use chrono::{DateTime, Duration, Utc};
use jsonwebtoken::jwk::JwkSet;
use openssl::sha::sha256;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

const EMPTY_VALUE: &str = "<empty>";
const SSO_VALIDATION_TOKEN_TTL_MINUTES: i64 = 10;

#[derive(Clone)]
pub struct SsoDraftConfig {
    pub provider: String,
    pub tenant_id: Option<String>,
    pub client_id: String,
    pub client_secret: String,
    pub issuer_url: String,
    pub redirect_url: String,
    pub configuration: OidcProviderConfiguration,
}

#[derive(Debug, Serialize, Deserialize)]
struct SsoValidationTokenClaims {
    provider_id: Uuid,
    user_id: Uuid,
    config_hash: String,
    exp: usize,
}

impl Claiming for SsoValidationTokenClaims {}

impl SsoValidationTokenClaims {
    fn new(provider_id: Uuid, user_id: Uuid, config_hash: String) -> (Self, DateTime<Utc>) {
        let expires_at = Utc::now() + Duration::minutes(SSO_VALIDATION_TOKEN_TTL_MINUTES);
        (
            Self {
                provider_id,
                user_id,
                config_hash,
                exp: expires_at.timestamp().max(0) as usize,
            },
            expires_at,
        )
    }
}

fn extract_frontend_origin(frontend_hosted_url: &str) -> Result<String, AuthError> {
    let parsed = Url::parse(frontend_hosted_url).map_err(|_| AuthError::InvalidRedirectUri {
        redirect_uri: Some(frontend_hosted_url.to_string()),
    })?;
    let host = parsed
        .host_str()
        .ok_or_else(|| AuthError::InvalidRedirectUri {
            redirect_uri: Some(frontend_hosted_url.to_string()),
        })?;
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    Ok(format!("{}://{host}{port}", parsed.scheme()))
}

fn normalize_secret_for_compare(value: &str) -> String {
    if value == EMPTY_VALUE {
        String::new()
    } else {
        value.to_string()
    }
}

pub fn resolve_redirect_url(
    provider: &str,
    requested_redirect_url: Option<&String>,
    frontend_hosted_url: Option<&String>,
    existing_redirect_url: &str,
) -> Result<String, AuthError> {
    let is_apple = provider.eq_ignore_ascii_case("apple");
    let derived_from_frontend = if let Some(frontend_hosted_url) = frontend_hosted_url {
        let origin = extract_frontend_origin(frontend_hosted_url)?;
        (!is_apple).then(|| format!("{origin}/auth/{provider}/callback"))
    } else {
        None
    };

    let redirect_url = if let Some(redirect_url) = requested_redirect_url {
        if let Some(derived) = derived_from_frontend.as_ref() {
            if redirect_url != derived {
                return Err(AuthError::InvalidRedirectUri {
                    redirect_uri: Some(redirect_url.clone()),
                });
            }
        }
        redirect_url.clone()
    } else if let Some(derived) = derived_from_frontend {
        derived
    } else {
        existing_redirect_url.to_string()
    };
    validate_redirect_url_for_provider(provider, &redirect_url).map_err(|_| {
        AuthError::InvalidRedirectUri {
            redirect_uri: Some(redirect_url.clone()),
        }
    })?;
    Ok(redirect_url)
}

// Where sign-in returns when nothing more specific is known: the workspace address in REDIRECT_URL.
pub fn workspace_redirect_url(provider: &str) -> String {
    let origin =
        std::env::var("REDIRECT_URL").unwrap_or_else(|_| "http://localhost:8080".to_string());
    format!("{}/auth/{provider}/callback", origin.trim_end_matches('/'))
}

pub fn new_provider_redirect_url(
    provider: &str,
    requested_redirect_url: Option<&String>,
    frontend_hosted_url: Option<&String>,
) -> Result<String, AuthError> {
    resolve_redirect_url(
        provider,
        requested_redirect_url,
        frontend_hosted_url,
        &workspace_redirect_url(provider),
    )
}

pub fn build_draft_config(
    app_state: &SharedState,
    model: &sso_providers::Model,
    provider: Option<&String>,
    tenant_id: Option<&String>,
    client_id: Option<&String>,
    client_secret: Option<&String>,
    issuer_url: Option<&String>,
    redirect_url: Option<&String>,
    frontend_hosted_url: Option<&String>,
    configuration: Option<&OidcProviderConfiguration>,
) -> Result<SsoDraftConfig, AuthError> {
    let provider_input = provider
        .map(|p| p.trim().to_lowercase())
        .unwrap_or_else(|| model.provider.trim().to_lowercase());
    let provider =
        normalize_provider_slug(&provider_input).map_err(|_| AuthError::InvalidProvider {
            provider: Some(provider_input),
        })?;
    ensure_slug_change_allowed(&model.provider, &provider)?;
    let tenant_id = tenant_id.cloned().or_else(|| model.tenant_id.clone());
    let decrypted_existing_secret =
        decrypt_key(&app_state.settings.auth.app_key, &model.client_secret)
            .unwrap_or_else(|_| String::new());
    let redirect_url = resolve_redirect_url(
        &provider,
        redirect_url,
        frontend_hosted_url,
        &model.redirect_url,
    )?;
    let issuer_url = issuer_url
        .map(|issuer_url| normalize_issuer_url(issuer_url))
        .unwrap_or_else(|| model.issuer_url.clone());
    validate_issuer_url_for_provider(&provider, &issuer_url).map_err(|_| {
        AuthError::InvalidProvider {
            provider: Some(provider.clone()),
        }
    })?;
    let configuration = configuration.cloned().unwrap_or(
        OidcProviderConfiguration::from_value_for_provider(model.configuration.as_ref(), &provider)
            .map_err(|_| AuthError::InvalidProvider {
                provider: Some(provider.clone()),
            })?,
    );
    configuration
        .validate_for_provider(&provider)
        .map_err(|_| AuthError::InvalidProvider {
            provider: Some(provider.clone()),
        })?;
    // Validation and sign-in send the client secret to the provider's token endpoint, so a stored
    // secret is never reused for a new destination; it must be entered again.
    if client_secret.is_none()
        && secret_destination_changed(model, &provider, &tenant_id, &issuer_url, &configuration)
    {
        return Err(AuthError::InvalidRequest {
            field: "client_secret",
        });
    }

    Ok(SsoDraftConfig {
        provider,
        tenant_id,
        client_id: client_id
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| model.client_id.clone()),
        client_secret: client_secret
            .map(|value| value.trim().to_string())
            .unwrap_or_else(|| decrypted_existing_secret.clone()),
        issuer_url,
        redirect_url,
        configuration,
    })
}

pub fn secret_destination_changed(
    model: &sso_providers::Model,
    provider: &str,
    tenant_id: &Option<String>,
    issuer_url: &str,
    configuration: &OidcProviderConfiguration,
) -> bool {
    let stored_oauth2 = OidcProviderConfiguration::from_value_for_provider(
        model.configuration.as_ref(),
        &model.provider,
    )
    .map(|stored| stored.oauth2)
    .ok()
    .flatten();
    provider != model.provider.trim().to_lowercase()
        || tenant_id != &model.tenant_id
        || issuer_url != model.issuer_url
        || configuration.oauth2 != stored_oauth2
}

// The runtime ignores stored credentials while proxy mode is on, so new ones turn it off; an
// echoed placeholder client id alone is not a switch.
pub fn leaves_grengin_proxy(
    model: &sso_providers::Model,
    client_id: Option<&str>,
    client_secret: Option<&str>,
) -> Result<bool, AuthError> {
    if !model.use_grengin_proxy {
        return Ok(false);
    }
    let new_client_id =
        client_id.is_some_and(|id| !id.trim().is_empty() && id.trim() != model.client_id);
    let new_secret = client_secret.is_some_and(|secret| !secret.trim().is_empty());
    match (new_client_id, new_secret) {
        (false, false) => Ok(false),
        (true, true) => Ok(true),
        (false, true) => Err(AuthError::InvalidRequest { field: "client_id" }),
        (true, false) => Err(AuthError::InvalidRequest {
            field: "client_secret",
        }),
    }
}

// Env bootstrap and the login routes key Google and Azure by slug, so those slugs never move.
fn ensure_slug_change_allowed(current: &str, next: &str) -> Result<(), AuthError> {
    if current == next || (is_editable(current) && is_editable(next)) {
        return Ok(());
    }
    Err(AuthError::InvalidProvider {
        provider: Some(next.to_string()),
    })
}

pub fn has_sensitive_changes(
    app_state: &SharedState,
    model: &sso_providers::Model,
    draft: &SsoDraftConfig,
) -> bool {
    let existing_secret = decrypt_key(&app_state.settings.auth.app_key, &model.client_secret)
        .unwrap_or_else(|_| String::new());
    let existing_configuration = OidcProviderConfiguration::from_value_for_provider(
        model.configuration.as_ref(),
        &model.provider,
    )
    .unwrap_or_default();
    draft.provider != model.provider.to_lowercase()
        || draft.tenant_id != model.tenant_id
        || draft.client_id != model.client_id
        || normalize_secret_for_compare(&draft.client_secret)
            != normalize_secret_for_compare(&existing_secret)
        || draft.issuer_url != model.issuer_url
        || draft.redirect_url != model.redirect_url
        || draft.configuration != existing_configuration
}

pub fn config_hash(draft: &SsoDraftConfig) -> String {
    let configuration = serde_json::to_string(&draft.configuration).unwrap_or_default();
    let material = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}",
        draft.provider.trim().to_lowercase(),
        draft
            .tenant_id
            .clone()
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        draft.client_id.trim(),
        normalize_secret_for_compare(draft.client_secret.trim()),
        draft.issuer_url.trim().to_lowercase(),
        draft.redirect_url.trim(),
        configuration,
    );
    sha256(material.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

pub fn issue_validation_token(
    provider_id: Uuid,
    user_id: Uuid,
    draft: &SsoDraftConfig,
) -> (String, DateTime<Utc>) {
    issue_validation_token_for_hash(provider_id, user_id, config_hash(draft))
}

pub fn issue_validation_token_for_hash(
    provider_id: Uuid,
    user_id: Uuid,
    config_hash: String,
) -> (String, DateTime<Utc>) {
    let (claims, expires_at) = SsoValidationTokenClaims::new(provider_id, user_id, config_hash);
    (claims.get_token_string(), expires_at)
}

pub fn validate_validation_token(
    token: &str,
    provider_id: Uuid,
    user_id: Uuid,
    expected_hash: &str,
) -> Result<(), AuthError> {
    let claims =
        SsoValidationTokenClaims::from_token_string(token).map_err(|_| AuthError::InvalidToken)?;
    if claims.provider_id != provider_id
        || claims.user_id != user_id
        || claims.config_hash != expected_hash
    {
        return Err(AuthError::InvalidToken);
    }
    Ok(())
}

pub fn normalize_allowed_domains(domains: &[String]) -> Vec<String> {
    let mut normalized = domains
        .iter()
        .map(|domain| domain.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|domain| !domain.is_empty())
        .collect::<Vec<_>>();
    normalized.sort();
    normalized.dedup();
    normalized
}

pub fn grengin_proxy_config_hash(
    provider: &str,
    tenant_id: Option<&str>,
    redirect_url: &str,
    allowed_domains: &[String],
) -> String {
    let domains = normalize_allowed_domains(allowed_domains);
    let domains = serde_json::to_string(&domains).unwrap_or_default();
    let material = format!(
        "grengin-proxy-v1\n{}\n{}\n{}\n{}",
        provider.trim().to_ascii_lowercase(),
        tenant_id.unwrap_or_default().trim().to_ascii_lowercase(),
        redirect_url.trim(),
        domains,
    );
    sha256(material.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

pub async fn validate_grengin_proxy(app_state: &SharedState) -> Result<(bool, String), AuthError> {
    let sso_client = &app_state.sso_client;
    let response = sso_client
        .send(sso_client.get(sso_proxy_jwks_url()))
        .await
        .map_err(|error| {
            eprintln!("Grengin SSO proxy validation request failed: {error}");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    if !response.status.is_success() {
        return Ok((
            false,
            "Grengin SSO proxy verification endpoint is unavailable".to_string(),
        ));
    }
    let jwks = response.json::<JwkSet>().map_err(|error| {
        eprintln!("Grengin SSO proxy JWKS validation failed: {error}");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    if jwks.keys.is_empty() {
        return Ok((
            false,
            "Grengin SSO proxy published no verification keys".to_string(),
        ));
    }
    Ok((true, "Grengin SSO proxy connection validated".to_string()))
}

fn parse_oauth_error(body: &str) -> (String, String) {
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let error = value
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_lowercase();
    let error_description = value
        .get("error_description")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_lowercase();
    (error, error_description)
}

async fn probe_google_config(
    app_state: &SharedState,
    draft: &SsoDraftConfig,
) -> Result<(bool, String), AuthError> {
    let sso_client = &app_state.sso_client;
    let request = sso_client
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", draft.client_id.as_str()),
            ("client_secret", draft.client_secret.as_str()),
            ("grant_type", "authorization_code"),
            ("code", "grengin-sso-validation-probe"),
            ("redirect_uri", draft.redirect_url.as_str()),
        ]);
    let response = sso_client.send(request).await.map_err(|e| {
        eprintln!("google validation request failed: {e}");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    let status = response.status;
    let (error, description) = parse_oauth_error(&response.text());
    if error == "invalid_grant" {
        return Ok((
            true,
            "Google SSO credentials and redirect URI validated".to_string(),
        ));
    }
    if error.contains("redirect_uri") || description.contains("redirect_uri") {
        return Ok((false, "Google redirect URI is invalid".to_string()));
    }
    if error == "invalid_client"
        || description.contains("invalid client")
        || description.contains("unauthorized")
    {
        return Ok((false, "Google client credentials are invalid".to_string()));
    }
    Ok((
        false,
        format!("Google validation failed with status {}", status.as_u16()),
    ))
}

async fn probe_azure_config(
    app_state: &SharedState,
    draft: &SsoDraftConfig,
) -> Result<(bool, String), AuthError> {
    let tenant_id = draft
        .tenant_id
        .clone()
        .unwrap_or_else(|| "common".to_string());
    let token_url = format!("https://login.microsoftonline.com/{tenant_id}/oauth2/v2.0/token");
    let sso_client = &app_state.sso_client;
    let request = sso_client.post(token_url).form(&[
        ("client_id", draft.client_id.as_str()),
        ("client_secret", draft.client_secret.as_str()),
        ("grant_type", "authorization_code"),
        ("code", "grengin-sso-validation-probe"),
        ("redirect_uri", draft.redirect_url.as_str()),
    ]);
    let response = sso_client.send(request).await.map_err(|e| {
        eprintln!("azure validation request failed: {e}");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    let status = response.status;
    let (error, description) = parse_oauth_error(&response.text());
    if error == "invalid_grant" {
        return Ok((
            true,
            "Azure SSO credentials and redirect URI validated".to_string(),
        ));
    }
    if description.contains("aadsts50011") || description.contains("reply url") {
        return Ok((false, "Azure redirect URI is invalid".to_string()));
    }
    if error == "invalid_client"
        || description.contains("aadsts7000215")
        || description.contains("aadsts700016")
        || description.contains("invalid client")
    {
        return Ok((false, "Azure client credentials are invalid".to_string()));
    }
    Ok((
        false,
        format!("Azure validation failed with status {}", status.as_u16()),
    ))
}

pub async fn validate_sso_draft(
    app_state: &SharedState,
    draft: &SsoDraftConfig,
) -> Result<(bool, String), AuthError> {
    if draft.client_id.trim().is_empty() || draft.client_id == EMPTY_VALUE {
        return Ok((false, "Client ID is required".to_string()));
    }
    if draft.client_secret.trim().is_empty() || draft.client_secret == EMPTY_VALUE {
        return Ok((false, "Client secret is required".to_string()));
    }
    draft
        .configuration
        .validate_for_provider(&draft.provider)
        .map_err(|_| AuthError::InvalidProvider {
            provider: Some(draft.provider.clone()),
        })?;
    if let Some(profile) = draft.configuration.oauth2.clone() {
        if !profile.supports_issuer(&draft.issuer_url) {
            return Ok((
                false,
                "The issuer must be the origin of the OAuth2 authorization URL".to_string(),
            ));
        }
        let adapter = OAuth2IdentityAdapter::new(
            profile,
            draft.client_id.clone(),
            draft.client_secret.clone(),
            draft.redirect_url.clone(),
        )
        .map_err(|_| AuthError::InvalidProvider {
            provider: Some(draft.provider.clone()),
        })?;
        return match adapter.validate_remote(&app_state.sso_client).await {
            Ok(true) => Ok((
                true,
                "OAuth2 client credentials and callback configuration validated".to_string(),
            )),
            Ok(false) => Ok((
                true,
                "OAuth2 configuration is valid; credentials are checked on the first sign-in"
                    .to_string(),
            )),
            Err(OAuth2AdapterError::InvalidCredentials) => {
                Ok((false, "OAuth2 client credentials are invalid".to_string()))
            }
            Err(OAuth2AdapterError::InvalidConfiguration) => {
                Ok((false, "OAuth2 configuration is invalid".to_string()))
            }
            Err(error) => {
                eprintln!("OAuth2 validation request failed: {error}");
                Err(AuthError::ServiceTemporarilyUnavailable)
            }
        };
    }
    match draft.provider.as_str() {
        "google" => probe_google_config(app_state, draft).await,
        "azure" => probe_azure_config(app_state, draft).await,
        _ => {
            build_discovered_oidc_client(
                &app_state.sso_client,
                &draft.issuer_url,
                draft.client_id.clone(),
                draft.client_secret.clone(),
                draft.redirect_url.clone(),
            )
            .await
            .map_err(|error| {
                eprintln!("OIDC discovery validation failed: {error:?}");
                AuthError::InvalidProvider {
                    provider: Some(draft.provider.clone()),
                }
            })?;
            Ok((
                true,
                "OIDC discovery and provider configuration validated".to_string(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::jwt::{KEYS, Keys};

    #[test]
    fn direct_credentials_take_a_provider_off_the_proxy() {
        let proxy = sso_providers::Model {
            use_grengin_proxy: true,
            client_id: "managed-by-grengin-proxy".to_string(),
            ..leave_proxy_fixture()
        };
        let leaves =
            |id: Option<&str>, secret: Option<&str>| leaves_grengin_proxy(&proxy, id, secret);
        assert!(matches!(leaves(None, None), Ok(false)));
        assert!(
            matches!(leaves(Some("managed-by-grengin-proxy"), None), Ok(false)),
            "an edit form echoing the placeholder stays on the proxy"
        );
        assert!(matches!(
            leaves(Some("own-client"), Some("secret")),
            Ok(true)
        ));
        assert!(matches!(
            leaves(Some("own-client"), None),
            Err(AuthError::InvalidRequest {
                field: "client_secret"
            })
        ));
        assert!(matches!(
            leaves(None, Some("secret")),
            Err(AuthError::InvalidRequest { field: "client_id" })
        ));
        let direct = sso_providers::Model {
            use_grengin_proxy: false,
            ..proxy.clone()
        };
        assert!(matches!(
            leaves_grengin_proxy(&direct, Some("own-client"), None),
            Ok(false)
        ));
    }

    #[test]
    fn built_in_provider_slugs_never_move() {
        assert!(ensure_slug_change_allowed("google", "google").is_ok());
        assert!(ensure_slug_change_allowed("keycloak", "okta").is_ok());
        assert!(ensure_slug_change_allowed("google", "google-old").is_err());
        assert!(ensure_slug_change_allowed("azure", "entra").is_err());
        assert!(ensure_slug_change_allowed("keycloak", "azure").is_err());
    }

    fn leave_proxy_fixture() -> sso_providers::Model {
        let now = chrono::Utc::now();
        sso_providers::Model {
            id: uuid::Uuid::new_v4(),
            provider: "google".to_string(),
            name: "Google".to_string(),
            tenant_id: None,
            client_id: "client".to_string(),
            client_secret: "secret".to_string(),
            issuer_url: "https://accounts.google.com".to_string(),
            redirect_url: "https://chat.example.com/auth/google/callback".to_string(),
            allowed_domains: Vec::new(),
            is_enabled: true,
            is_default: false,
            use_grengin_proxy: false,
            jit_provisioning: true,
            configuration: None,
            created_at: now,
            updated_at: now,
            bootstrapped_at: None,
            client_secret_expires_at: None,
        }
    }

    fn draft() -> SsoDraftConfig {
        SsoDraftConfig {
            provider: "keycloak".to_string(),
            tenant_id: None,
            client_id: "client-id".to_string(),
            client_secret: "client-secret".to_string(),
            issuer_url: "https://id.example.com/realms/acme".to_string(),
            redirect_url: "https://app.example.com/auth/keycloak/callback".to_string(),
            configuration: OidcProviderConfiguration::default(),
        }
    }

    #[test]
    fn validation_hash_covers_provider_configuration() {
        let first = draft();
        let mut second = first.clone();
        second.configuration.scopes.push("groups".to_string());

        assert_ne!(config_hash(&first), config_hash(&second));
    }

    #[test]
    fn proxy_hash_is_stable_for_equivalent_domain_lists() {
        let first = grengin_proxy_config_hash(
            "Azure",
            Some("COMMON"),
            "https://app.example.com/auth/azure/callback",
            &[" Example.com ".to_string(), "@example.com".to_string()],
        );
        let second = grengin_proxy_config_hash(
            "azure",
            Some("common"),
            "https://app.example.com/auth/azure/callback",
            &["example.com".to_string()],
        );

        assert_eq!(first, second);
    }

    #[test]
    fn proxy_hash_changes_with_security_sensitive_fields() {
        let domains = ["example.com".to_string()];
        let original = grengin_proxy_config_hash(
            "azure",
            Some("common"),
            "https://app.example.com/auth/azure/callback",
            &domains,
        );

        assert_ne!(
            original,
            grengin_proxy_config_hash(
                "azure",
                Some("tenant-id"),
                "https://app.example.com/auth/azure/callback",
                &domains,
            )
        );
        assert_ne!(
            original,
            grengin_proxy_config_hash(
                "azure",
                Some("common"),
                "https://other.example.com/auth/azure/callback",
                &domains,
            )
        );
        assert_ne!(
            original,
            grengin_proxy_config_hash(
                "azure",
                Some("common"),
                "https://app.example.com/auth/azure/callback",
                &["other.example".to_string()],
            )
        );
    }

    #[test]
    fn validation_token_is_bound_to_provider_user_and_configuration() {
        let _ = KEYS.set(Keys::new(b"sso-validation-test-secret"));
        let provider_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let config_hash = "expected-config-hash".to_string();
        let (token, _) = issue_validation_token_for_hash(provider_id, user_id, config_hash.clone());

        assert!(validate_validation_token(&token, provider_id, user_id, &config_hash).is_ok());
        assert!(matches!(
            validate_validation_token(&token, Uuid::new_v4(), user_id, &config_hash),
            Err(AuthError::InvalidToken)
        ));
        assert!(matches!(
            validate_validation_token(&token, provider_id, Uuid::new_v4(), &config_hash),
            Err(AuthError::InvalidToken)
        ));
        assert!(matches!(
            validate_validation_token(&token, provider_id, user_id, "changed-config-hash"),
            Err(AuthError::InvalidToken)
        ));
    }

    #[test]
    fn frontend_origin_cannot_override_derived_callback() {
        let error = resolve_redirect_url(
            "keycloak",
            Some(&"https://attacker.example/callback".to_string()),
            Some(&"https://app.example.com/login".to_string()),
            "https://app.example.com/auth/keycloak/callback",
        );
        assert!(matches!(error, Err(AuthError::InvalidRedirectUri { .. })));
    }

    #[test]
    fn apple_keeps_api_callback_when_frontend_origin_is_supplied() {
        let redirect = resolve_redirect_url(
            "apple",
            Some(&"https://api.example.com/auth/apple/callback".to_string()),
            Some(&"https://chat.example.com/login".to_string()),
            "https://api.example.com/auth/apple/callback",
        )
        .expect("Apple API callback");

        assert_eq!(redirect, "https://api.example.com/auth/apple/callback");
    }

    #[test]
    fn a_stored_secret_is_only_reused_for_its_own_destination() {
        let model = sso_providers::Model {
            id: Uuid::new_v4(),
            provider: "keycloak".to_string(),
            name: "Keycloak".to_string(),
            tenant_id: None,
            client_id: "client-id".to_string(),
            client_secret: String::new(),
            issuer_url: "https://id.example.com/realms/acme".to_string(),
            redirect_url: "https://app.example.com/auth/keycloak/callback".to_string(),
            allowed_domains: Vec::new(),
            is_enabled: true,
            is_default: false,
            use_grengin_proxy: false,
            jit_provisioning: false,
            configuration: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            bootstrapped_at: None,
            client_secret_expires_at: None,
        };
        let same = OidcProviderConfiguration::default();
        assert!(!secret_destination_changed(
            &model,
            "keycloak",
            &None,
            &model.issuer_url,
            &same
        ));
        assert!(secret_destination_changed(
            &model,
            "keycloak",
            &None,
            "https://attacker.example/realms/acme",
            &same
        ));
        assert!(secret_destination_changed(
            &model,
            "okta",
            &None,
            &model.issuer_url,
            &same
        ));
        assert!(secret_destination_changed(
            &model,
            "keycloak",
            &Some("other".to_string()),
            &model.issuer_url,
            &same
        ));
        let mut scopes_only = same.clone();
        scopes_only.scopes.push("groups".to_string());
        assert!(!secret_destination_changed(
            &model,
            "keycloak",
            &None,
            &model.issuer_url,
            &scopes_only
        ));
    }
}
