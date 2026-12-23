// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{
        claims::Claims,
        error::{AuthError, Error},
        permissions::PERMISSION_SSO_PROVIDERS_MANAGE,
    },
    dto::admin_sso_providers::{
        GrenginProxySetupRequest, GrenginProxySetupValidationRequest, SsoCallbackUrl,
        SsoCallbackUrlQuery, SsoProvider, SsoProviderCatalog, SsoProviderCreate,
        SsoProviderEditable, SsoProviderUpdate, SsoProviderValidationRequest,
        SsoProviderValidationResponse,
    },
    models::sso_providers,
    services::{
        authorization::{AuthorizationService, PermissionScopeMode},
        sso_provider_change::{LockedSsoProviders, ProviderChange},
        sso_provider_setup::{
            callback_url, create_provider, fold_setup_options, list_providers, provider_catalog,
            provider_detail, update_provider,
        },
        sso_provider_update::GrenginProxySettings,
        sso_validation::{
            build_draft_config, issue_validation_token, issue_validation_token_for_hash,
            validate_grengin_proxy, validate_sso_draft, validate_validation_token,
        },
    },
    state::SharedState,
};
use axum::{
    Json,
    extract::{Path, Query, State},
};
use chrono::Utc;
use reqwest::StatusCode;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait, IntoActiveModel};
use uuid::Uuid;

fn require_validation_token(token: Option<&str>) -> Result<&str, AuthError> {
    token
        .filter(|token| !token.trim().is_empty())
        .ok_or(AuthError::InvalidToken)
}

#[utoipa::path(
    get,
    path = "/admin/sso-providers",
    summary = "List SSO providers",
    tag = "admin",
    responses(
       (status = 200, body = Vec<SsoProvider>),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 404, content_type = "application/json", body = Error, description = "Email does not exist (code=6101)"),
       (status = 404, content_type = "application/json", body = Error, description = "Sso Provider not found (code=5003)"),
       (status = 503, content_type = "application/json", body = Error, description = "DB timeout/unavailable (code=5001/5000) or service temporarily unavailable (code=1000)"),
    )
)]
pub async fn get_sso_providers(
    claims: Claims,
    State(app_state): State<SharedState>,
) -> Result<(StatusCode, Json<Vec<SsoProvider>>), AuthError> {
    let providers = list_providers(&app_state, claims.user_id).await?;
    Ok((StatusCode::OK, Json(providers)))
}

#[utoipa::path(
    post,
    path = "/admin/sso-providers",
    tag = "admin",
    request_body = SsoProviderCreate,
    description = "Creates a disabled provider. Without `save_as_draft` every setup field is required (6405 names the missing ones); with it, whatever was sent is saved as a draft. `redirect_url` defaults to the callback under `frontend_hosted_url` or the workspace address; a discovery URL in `issuer_url` is reduced to its issuer.",
    responses(
        (status = 201, body = SsoProvider),
        (status = 400, content_type = "application/json", body = Error, description = "Invalid provider configuration"),
        (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token"),
        (status = 409, content_type = "application/json", body = Error, description = "Provider slug already exists, or setup incomplete without `save_as_draft` (code=6405)"),
    )
)]
pub async fn create_sso_provider(
    claims: Claims,
    State(app_state): State<SharedState>,
    Json(req): Json<SsoProviderCreate>,
) -> Result<(StatusCode, Json<SsoProvider>), AuthError> {
    let provider = create_provider(&app_state, claims.user_id, req).await?;
    Ok((StatusCode::CREATED, Json(provider)))
}

#[utoipa::path(
    get,
    path = "/admin/sso-providers/{provider_id}",
    summary = "Get an SSO provider",
    tag = "admin",
    responses(
       (status = 200, body = inline(SsoProviderEditable)),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 404, content_type = "application/json", body = Error, description = "Sso Provider not found (code=5003)"),
       (status = 503, content_type = "application/json", body = Error, description = "DB timeout/unavailable (code=5001/5000) or service temporarily unavailable (code=1000)"),
    )
)]
pub async fn get_sso_provider_by_id(
    claims: Claims,
    Path(provider_id): Path<Uuid>,
    State(app_state): State<SharedState>,
) -> Result<(StatusCode, Json<SsoProviderEditable>), AuthError> {
    let provider = provider_detail(&app_state, claims.user_id, provider_id).await?;
    Ok((StatusCode::OK, Json(provider)))
}

#[utoipa::path(
    post,
    path = "/admin/sso-providers/{provider_id}/validate",
    summary = "Validate an SSO provider's configuration",
    tag = "admin",
    responses(
       (status = 200, body = SsoProviderValidationResponse),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 404, content_type = "application/json", body = Error, description = "Sso Provider not found (code=5003)"),
       (status = 503, content_type = "application/json", body = Error, description = "Validation service unavailable"),
    )
)]
pub async fn validate_sso_provider_by_id(
    claims: Claims,
    Path(provider_id): Path<Uuid>,
    State(app_state): State<SharedState>,
    Json(mut req): Json<SsoProviderValidationRequest>,
) -> Result<(StatusCode, Json<SsoProviderValidationResponse>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_SSO_PROVIDERS_MANAGE,
            None,
            PermissionScopeMode::RequireOrgWide,
            Some(provider_id),
        )
        .await?;
    let model = sso_providers::Entity::find_by_id(provider_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("Db get one error: {}", e);
            AuthError::DbTimeout
        })?
        .ok_or(AuthError::DbNotFound)?;
    fold_setup_options(
        &model,
        req.provider.as_ref(),
        &mut req.configuration,
        req.use_pkce,
        req.link_by_verified_email,
    )?;

    let draft = build_draft_config(
        &app_state,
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

    let (valid, message) = validate_sso_draft(&app_state, &draft).await?;
    let (validation_token, validation_token_expires_at) = if valid {
        let (token, expires_at) = issue_validation_token(provider_id, claims.user_id, &draft);
        (Some(token), Some(expires_at))
    } else {
        (None, None)
    };

    Ok((
        StatusCode::OK,
        Json(SsoProviderValidationResponse {
            valid,
            message,
            redirect_url: draft.redirect_url,
            validation_token,
            validation_token_expires_at,
        }),
    ))
}

#[utoipa::path(
    delete,
    path = "/admin/sso-providers/{provider_id}",
    summary = "Delete an SSO provider",
    tag = "admin",
    responses(
       (status = 200, body = SsoProvider),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 404, content_type = "application/json", body = Error, description = "Sso Provider not found (code=5003)"),
       (status = 503, content_type = "application/json", body = Error, description = "DB timeout/unavailable (code=5001/5000) or service temporarily unavailable (code=1000)"),
    )
)]
pub async fn delete_sso_provider_by_id(
    claims: Claims,
    Path(provider_id): Path<Uuid>,
    State(app_state): State<SharedState>,
) -> Result<(StatusCode, &'static str), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_SSO_PROVIDERS_MANAGE,
            None,
            PermissionScopeMode::RequireOrgWide,
            Some(provider_id),
        )
        .await?;
    let locked = LockedSsoProviders::lock(&app_state).await?;
    let model = locked
        .find(provider_id)
        .ok_or(AuthError::ResourceNotFound)?;
    let mut active_model = model.into_active_model();
    active_model.client_id = Set("<empty>".to_string());
    active_model.client_secret = Set("<empty>".to_string());
    active_model.client_secret_expires_at = Set(None);
    active_model.updated_at = Set(Utc::now());
    active_model.is_default = Set(false);
    active_model.is_enabled = Set(false);
    active_model.use_grengin_proxy = Set(false);
    active_model.tenant_id = Set(None);
    active_model
        .update(locked.transaction())
        .await
        .map_err(|e| {
            eprintln!("Db get one error: {}", e);
            AuthError::DbTimeout
        })?;
    locked
        .commit(&app_state, ProviderChange::Remove(provider_id))
        .await?;
    Ok((StatusCode::OK, "Deleted successfully"))
}

#[utoipa::path(
    put,
    path = "/admin/sso-providers/{provider_id}",
    tag = "admin",
    description = "Updates a provider. `save_as_draft: true` saves the fields sent without validation or a validation token; the provider must be disabled, stays disabled, and can't change slug or proxy mode. Enabling a provider whose setup is incomplete fails with 6405 naming the missing fields. `use_pkce` and `link_by_verified_email` set the matching parts of `configuration`. `use_grengin_proxy: true` puts Google or Azure on the Grengin SSO proxy (no validation token; the proxy is checked server-side). `use_grengin_proxy: false` takes it off: with a new `client_id` and `client_secret` (plus a validation token) it signs in directly, otherwise it is disabled and its credentials cleared. Omitting the field keeps the current mode.",
    responses(
       (status = 200, body = SsoProvider),
       (status = 400, content_type = "application/json", body = Error, description = "Proxy requested for a provider other than Google or Azure (code=6200), or a field that conflicts with the requested mode (code=6307, `field` names it)"),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 409, content_type = "application/json", body = Error, description = "Change would leave no administrator able to sign in, or no working sign-in method at all (code=6403); or enabling a provider whose setup is incomplete (code=6405, `fields` lists what is missing)"),
       (status = 404, content_type = "application/json", body = Error, description = "Sso Provider not found (code=5003)"),
       (status = 503, content_type = "application/json", body = Error, description = "DB timeout/unavailable (code=5001/5000), or the Grengin SSO proxy could not be verified (code=6000)"),
    )
)]
pub async fn update_sso_provider_by_id(
    claims: Claims,
    Path(provider_id): Path<Uuid>,
    State(app_state): State<SharedState>,
    Json(req): Json<SsoProviderUpdate>,
) -> Result<(StatusCode, Json<SsoProvider>), AuthError> {
    let provider = update_provider(&app_state, claims.user_id, provider_id, req).await?;
    Ok((StatusCode::OK, Json(provider)))
}

#[utoipa::path(
    get,
    path = "/admin/sso-providers/catalog",
    tag = "admin",
    description = "Providers the Authentication page offers, grouped `via_grengin` (the Grengin SSO proxy) and `direct` (the workspace's own app), with the workspace's `deployment_type` and whether the proxy is available. `provider_id` names the saved provider an entry edits.",
    responses(
       (status = 200, body = SsoProviderCatalog),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 503, content_type = "application/json", body = Error, description = "DB timeout/unavailable (code=5001/5000)"),
    )
)]
pub async fn get_sso_provider_catalog(
    claims: Claims,
    State(app_state): State<SharedState>,
) -> Result<(StatusCode, Json<SsoProviderCatalog>), AuthError> {
    let catalog = provider_catalog(&app_state, claims.user_id).await?;
    Ok((StatusCode::OK, Json(catalog)))
}

#[utoipa::path(
    get,
    path = "/admin/sso-providers/callback-url",
    tag = "admin",
    params(SsoCallbackUrlQuery),
    description = "The redirect URL to register with the identity provider before the Grengin provider exists. `frontend_hosted_url` gives the web app's address; without it the workspace address is used.",
    responses(
       (status = 200, body = SsoCallbackUrl),
       (status = 400, content_type = "application/json", body = Error, description = "Invalid provider slug (code=6200) or frontend address"),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
    )
)]
pub async fn get_sso_callback_url(
    claims: Claims,
    State(app_state): State<SharedState>,
    Query(query): Query<SsoCallbackUrlQuery>,
) -> Result<(StatusCode, Json<SsoCallbackUrl>), AuthError> {
    let callback = callback_url(&app_state, claims.user_id, query).await?;
    Ok((StatusCode::OK, Json(callback)))
}

// ─── Grengin SSO Proxy ────────────────────────────────────────────────────────

#[utoipa::path(
    post,
    path = "/admin/sso-providers/{provider_id}/quick-setup/validate",
    summary = "Validate a via-Grengin SSO setup",
    tag = "admin",
    request_body = GrenginProxySetupValidationRequest,
    responses(
       (status = 200, body = SsoProviderValidationResponse),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 404, content_type = "application/json", body = Error, description = "SSO provider not found"),
       (status = 503, content_type = "application/json", body = Error, description = "Validation service unavailable"),
    )
)]
pub async fn validate_grengin_proxy_setup(
    claims: Claims,
    Path(provider_id): Path<Uuid>,
    State(app_state): State<SharedState>,
    Json(body): Json<GrenginProxySetupValidationRequest>,
) -> Result<(StatusCode, Json<SsoProviderValidationResponse>), AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_SSO_PROVIDERS_MANAGE,
            None,
            PermissionScopeMode::RequireOrgWide,
            Some(provider_id),
        )
        .await?;
    let model = sso_providers::Entity::find_by_id(provider_id)
        .one(&app_state.database)
        .await
        .map_err(|error| {
            eprintln!("db error fetching provider for proxy validation: {error:?}");
            AuthError::DbTimeout
        })?
        .ok_or(AuthError::ResourceNotFound)?;
    let settings = GrenginProxySettings::for_provider(
        &model,
        &body.allowed_domains,
        body.tenant_id.as_deref(),
    )?;
    let expected_hash = settings.config_hash(&model.provider);
    let (valid, message) = validate_grengin_proxy(&app_state).await?;
    let (validation_token, validation_token_expires_at) = if valid {
        let (token, expires_at) =
            issue_validation_token_for_hash(provider_id, claims.user_id, expected_hash);
        (Some(token), Some(expires_at))
    } else {
        (None, None)
    };

    Ok((
        StatusCode::OK,
        Json(SsoProviderValidationResponse {
            valid,
            message,
            redirect_url: settings.redirect_url,
            validation_token,
            validation_token_expires_at,
        }),
    ))
}

/// POST /admin/sso-providers/:provider_id/quick-setup
///
/// Activate the Grengin SSO proxy for a provider. The instance does not need
/// local OAuth client credentials. OAuth exchange happens on the Grengin worker
/// and the callback is relayed back to this instance with a signed assertion.
///
/// The admin only needs to supply:
///   - `allowed_domains` — email domains permitted to sign in (e.g. ["acme.com"])
///   - `tenant_id`       — Azure only: the directory tenant (defaults to "common")
///   - `validation_token` — token returned by the matching quick-setup validation request
#[utoipa::path(
    post,
    path = "/admin/sso-providers/{provider_id}/quick-setup",
    tag = "admin",
    request_body = GrenginProxySetupRequest,
    responses(
       (status = 200, description = "Grengin SSO proxy enabled"),
       (status = 401, content_type = "application/json", body = Error, description = "Missing, expired, or configuration-mismatched validation token"),
       (status = 404, content_type = "application/json", body = Error, description = "SSO provider not found"),
       (status = 503, content_type = "application/json", body = Error, description = "Database or validation service unavailable"),
    )
)]
pub async fn quick_setup_grengin_proxy(
    claims: Claims,
    Path(provider_id): Path<Uuid>,
    State(app_state): State<SharedState>,
    Json(body): Json<GrenginProxySetupRequest>,
) -> Result<StatusCode, AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_SSO_PROVIDERS_MANAGE,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;

    let locked = LockedSsoProviders::lock(&app_state).await?;
    let model = locked
        .find(provider_id)
        .ok_or(AuthError::ResourceNotFound)?;

    let settings = GrenginProxySettings::for_provider(
        &model,
        &body.allowed_domains,
        body.tenant_id.as_deref(),
    )?;
    validate_validation_token(
        require_validation_token(body.validation_token.as_deref())?,
        provider_id,
        claims.user_id,
        &settings.config_hash(&model.provider),
    )?;

    let mut active = model.into_active_model();
    settings.apply(&mut active, &app_state.settings.auth.app_key)?;
    active.is_enabled = Set(true);
    if let Some(jit_provisioning) = body.jit_provisioning {
        active.jit_provisioning = Set(jit_provisioning);
    }
    active.updated_at = Set(Utc::now());

    let saved = active.update(locked.transaction()).await.map_err(|e| {
        eprintln!("db update error: {e:?}");
        AuthError::DbTimeout
    })?;
    locked
        .commit(&app_state, ProviderChange::Replace(&saved))
        .await?;
    Ok(StatusCode::OK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    #[test]
    fn proxy_setup_requires_a_non_empty_validation_token() {
        let missing_token = require_validation_token(None).expect_err("missing token");
        assert_eq!(
            missing_token.into_response().status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(matches!(
            require_validation_token(Some("  ")),
            Err(AuthError::InvalidToken)
        ));
        assert_eq!(
            require_validation_token(Some("validated-token")).expect("validation token"),
            "validated-token"
        );
    }
}
