// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::provider_config::OidcProviderConfiguration;

pub struct SsoProviderTemplate {
    pub name: String,
    pub provider: String,
    pub issuer_url: String,
    pub redirect_url: String,
    pub tenant_id: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct SsoProvider {
    pub id: Uuid,
    pub provider: String,
    pub name: String,
    pub client_id: String,
    #[serde(rename = "client_secret_preview")]
    #[schema(value_type = String, rename = "client_secret_preview")]
    pub client_secret: String,
    pub issuer_url: String,
    pub redirect_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    pub allowed_domains: Vec<String>,
    pub is_enabled: bool,
    pub use_grengin_proxy: bool,
    pub jit_provisioning: bool,
    pub configuration: OidcProviderConfiguration,
    pub status: SsoProviderStatus,
    // What sign-in still needs while the status is `draft`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_fields: Vec<String>,
    pub health: SsoProviderHealth,
    pub use_pkce: bool,
    pub link_by_verified_email: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret_expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SsoProviderStatus {
    Draft,
    Configured,
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SsoHealthStatus {
    Active,
    NeedsAttention,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SsoHealthReason {
    SetupIncomplete,
    ProviderUnavailable,
    ClientSecretExpired,
    ClientSecretExpiring,
    ClientCredentialsRejected,
    ClientNotAuthorized,
    RedirectUriMismatch,
    ProviderUnreachable,
    ProviderError,
    TokenVerificationFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct SsoProviderHealth {
    pub status: SsoHealthStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<SsoHealthReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sign_in_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failure_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentType {
    Cloud,
    SelfHosted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SsoProviderGroup {
    ViaGrengin,
    Direct,
}

#[derive(Serialize, ToSchema)]
pub struct SsoProviderCatalogEntry {
    pub provider: String,
    pub name: String,
    pub group: SsoProviderGroup,
    pub description: String,
    pub coming_soon: bool,
    pub required_fields: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_url: Option<String>,
    // The saved provider with this slug, which this entry's setup edits instead of creating one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<Uuid>,
}

#[derive(Serialize, ToSchema)]
pub struct SsoProviderCatalog {
    pub deployment_type: DeploymentType,
    pub grengin_proxy_available: bool,
    pub providers: Vec<SsoProviderCatalogEntry>,
}

#[derive(Deserialize, ToSchema, utoipa::IntoParams)]
pub struct SsoCallbackUrlQuery {
    pub provider: String,
    pub frontend_hosted_url: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct SsoCallbackUrl {
    pub provider: String,
    pub redirect_url: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrenginProxySetupRequest {
    pub allowed_domains: Vec<String>,
    pub tenant_id: Option<String>,
    pub jit_provisioning: Option<bool>,
    pub validation_token: Option<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrenginProxySetupValidationRequest {
    pub allowed_domains: Vec<String>,
    pub tenant_id: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct EditableField {
    pub editable: bool,
    pub value: String,
}

#[derive(Serialize, ToSchema)]
pub struct SsoProviderEditable {
    pub id: Uuid,
    pub provider: EditableField,
    pub name: EditableField,
    pub client_id: EditableField,
    #[serde(rename = "client_secret_preview")]
    #[schema(value_type = String, rename = "client_secret_preview")]
    pub client_secret: Option<EditableField>,
    pub issuer_url: EditableField,
    pub redirect_url: EditableField,
    pub tenant_id: Option<EditableField>,
    pub allowed_domains: Vec<String>,
    pub is_enabled: bool,
    pub use_grengin_proxy: bool,
    pub jit_provisioning: bool,
    pub configuration: OidcProviderConfiguration,
    pub status: SsoProviderStatus,
    // What sign-in still needs while the status is `draft`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_fields: Vec<String>,
    pub health: SsoProviderHealth,
    pub use_pkce: bool,
    pub link_by_verified_email: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret_expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SsoProviderUpdate {
    pub provider: Option<String>,
    pub tenant_id: Option<String>,
    pub name: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub issuer_url: Option<String>,
    pub redirect_url: Option<String>,
    pub frontend_hosted_url: Option<String>,
    pub validation_token: Option<String>,
    pub allowed_domains: Option<Vec<String>>,
    pub is_enabled: Option<bool>,
    pub use_grengin_proxy: Option<bool>,
    pub jit_provisioning: Option<bool>,
    pub configuration: Option<OidcProviderConfiguration>,
    // Saves what was sent, complete or not, without validation; the provider stays disabled.
    #[serde(default)]
    pub save_as_draft: bool,
    pub use_pkce: Option<bool>,
    pub link_by_verified_email: Option<bool>,
    // Absent keeps the stored date, null clears it.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<DateTime<Utc>>)]
    pub client_secret_expires_at: Option<Option<DateTime<Utc>>>,
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SsoProviderCreate {
    pub provider: String,
    pub name: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub issuer_url: Option<String>,
    // Derived from `frontend_hosted_url` or the workspace address when absent.
    pub redirect_url: Option<String>,
    pub frontend_hosted_url: Option<String>,
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    #[serde(default = "default_true")]
    pub jit_provisioning: bool,
    #[serde(default)]
    pub configuration: OidcProviderConfiguration,
    #[serde(default)]
    pub save_as_draft: bool,
    pub use_pkce: Option<bool>,
    pub link_by_verified_email: Option<bool>,
    pub client_secret_expires_at: Option<DateTime<Utc>>,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SsoProviderValidationRequest {
    pub provider: Option<String>,
    pub tenant_id: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub issuer_url: Option<String>,
    pub redirect_url: Option<String>,
    pub frontend_hosted_url: Option<String>,
    pub configuration: Option<OidcProviderConfiguration>,
    pub use_pkce: Option<bool>,
    pub link_by_verified_email: Option<bool>,
}

#[derive(Serialize, ToSchema)]
pub struct SsoProviderValidationResponse {
    pub valid: bool,
    pub message: String,
    pub redirect_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation_token_expires_at: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_payload_uses_snake_case_with_camel_case_configuration() {
        let request: SsoProviderCreate = serde_json::from_value(serde_json::json!({
            "provider": "keycloak",
            "name": "Keycloak",
            "client_id": "client-id",
            "client_secret": "client-secret",
            "issuer_url": "https://id.example.com/realms/acme",
            "redirect_url": "https://app.example.com/auth/keycloak/callback",
            "configuration": {
                "version": "1.0",
                "scopes": ["openid", "email"],
                "authorizationParams": {"prompt": "login"},
                "emailLinking": "verifiedEmail",
                "autoRedirect": false
            }
        }))
        .expect("snake_case provider request");

        assert_eq!(request.client_id.as_deref(), Some("client-id"));
        assert_eq!(request.configuration.scopes, ["openid", "email"]);
    }

    #[test]
    fn update_payload_rejects_camel_case_api_fields() {
        let request = serde_json::from_value::<SsoProviderUpdate>(serde_json::json!({
            "clientId": "silently-ignored-without-deny-unknown-fields"
        }));
        assert!(request.is_err());
    }
}
