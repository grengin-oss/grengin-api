// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{
        claims::Claims,
        encryption::encrypt_key,
        error::{AuthError, Error},
        permissions::{PERMISSION_SSO_PROVIDERS_MANAGE, PERMISSION_SSO_PROVIDERS_VIEW},
        provider_config::{
            OidcProviderConfiguration, normalize_provider_slug, validate_issuer_url_for_provider,
            validate_redirect_url_for_provider,
        },
        sso_provider::is_editable,
    },
    dto::admin_sso_providers::{
        EditableField, GrenginProxySetupRequest, GrenginProxySetupValidationRequest, SsoProvider,
        SsoProviderCreate, SsoProviderEditable, SsoProviderUpdate, SsoProviderValidationRequest,
        SsoProviderValidationResponse,
    },
    models::sso_providers,
    services::{
        authorization::{AuthorizationService, PermissionScopeMode},
        sso_provider_change::{LockedSsoProviders, ProviderChange},
        sso_provider_update::{
            GrenginProxySettings, ProxyModeChange, client_secret_preview, direct_update,
            disable_proxy_update, proxy_update,
        },
        sso_validation::{
            build_draft_config, issue_validation_token, issue_validation_token_for_hash,
            validate_grengin_proxy, validate_sso_draft, validate_validation_token,
        },
    },
    state::SharedState,
};
use axum::{
    Json,
    extract::{Path, State},
};
use chrono::Utc;
use reqwest::StatusCode;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter,
};
use uuid::Uuid;

fn configuration_from_model(model: &sso_providers::Model) -> OidcProviderConfiguration {
    OidcProviderConfiguration::from_value_for_provider(
        model.configuration.as_ref(),
        &model.provider,
    )
    .unwrap_or_default()
}

fn provider_response(
    app_state: &SharedState,
    model: sso_providers::Model,
    manages: bool,
) -> SsoProvider {
    let configuration = configuration_from_model(&model);
    SsoProvider {
        id: model.id,
        redirect_url: model.redirect_url,
        provider: model.provider,
        name: model.name,
        client_id: model.client_id,
        client_secret: client_secret_preview(app_state, model.client_secret, manages),
        issuer_url: model.issuer_url,
        tenant_id: model.tenant_id,
        allowed_domains: model.allowed_domains,
        is_enabled: model.is_enabled,
        use_grengin_proxy: model.use_grengin_proxy,
        jit_provisioning: model.jit_provisioning,
        configuration,
        created_at: model.created_at,
        updated_at: model.updated_at,
    }
}

fn require_validation_token(token: Option<&str>) -> Result<&str, AuthError> {
    token
        .filter(|token| !token.trim().is_empty())
        .ok_or(AuthError::InvalidToken)
}

#[utoipa::path(
    get,
    path = "/admin/sso-providers",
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
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_SSO_PROVIDERS_VIEW,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;
    let manages = authz
        .holds_org_wide(claims.user_id, PERMISSION_SSO_PROVIDERS_MANAGE)
        .await?;
    let models = sso_providers::Entity::find()
        .all(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("Db get all error: {:?}", e);
            AuthError::DbTimeout
        })?;
    let response = models
        .into_iter()
        .map(|model| provider_response(&app_state, model, manages))
        .collect();
    Ok((StatusCode::OK, Json(response)))
}

#[utoipa::path(
    post,
    path = "/admin/sso-providers",
    tag = "admin",
    request_body = SsoProviderCreate,
    responses(
        (status = 201, body = SsoProvider),
        (status = 400, content_type = "application/json", body = Error, description = "Invalid provider configuration"),
        (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token"),
        (status = 409, content_type = "application/json", body = Error, description = "Provider slug already exists"),
    )
)]
pub async fn create_sso_provider(
    claims: Claims,
    State(app_state): State<SharedState>,
    Json(req): Json<SsoProviderCreate>,
) -> Result<(StatusCode, Json<SsoProvider>), AuthError> {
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

    let provider =
        normalize_provider_slug(&req.provider).map_err(|_| AuthError::InvalidProvider {
            provider: Some(req.provider.clone()),
        })?;
    validate_issuer_url_for_provider(&provider, &req.issuer_url).map_err(|_| {
        AuthError::InvalidProvider {
            provider: Some(provider.clone()),
        }
    })?;
    validate_redirect_url_for_provider(&provider, &req.redirect_url).map_err(|_| {
        AuthError::InvalidRedirectUri {
            redirect_uri: Some(req.redirect_url.clone()),
        }
    })?;
    req.configuration
        .validate_for_provider(&provider)
        .map_err(|_| AuthError::InvalidProvider {
            provider: Some(provider.clone()),
        })?;

    let exists = sso_providers::Entity::find()
        .filter(sso_providers::Column::Provider.eq(&provider))
        .one(&app_state.database)
        .await
        .map_err(|_| AuthError::DbTimeout)?
        .is_some();
    if exists {
        return Err(AuthError::DbConflict);
    }

    let mut allowed_domains = req
        .allowed_domains
        .into_iter()
        .map(|domain| domain.trim().trim_start_matches('@').to_ascii_lowercase())
        .filter(|domain| !domain.is_empty())
        .collect::<Vec<_>>();
    allowed_domains.sort();
    allowed_domains.dedup();
    let now = Utc::now();
    let model = sso_providers::ActiveModel {
        id: Set(Uuid::new_v4()),
        provider: Set(provider.clone()),
        name: Set(req.name.trim().to_string()),
        tenant_id: Set(req.tenant_id),
        client_id: Set(req.client_id.trim().to_string()),
        client_secret: Set(encrypt_key(
            &app_state.settings.auth.app_key,
            req.client_secret.trim().as_bytes(),
        )
        .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?),
        issuer_url: Set(req.issuer_url),
        redirect_url: Set(req.redirect_url),
        allowed_domains: Set(allowed_domains),
        is_enabled: Set(false),
        is_default: Set(false),
        use_grengin_proxy: Set(false),
        jit_provisioning: Set(req.jit_provisioning),
        configuration: Set(Some(
            serde_json::to_value(req.configuration)
                .map_err(|_| AuthError::InvalidCallbackParameters)?,
        )),
        created_at: Set(now),
        updated_at: Set(now),
        bootstrapped_at: Set(Some(now)),
    }
    .insert(&app_state.database)
    .await
    .map_err(|error| {
        eprintln!("DB insert SSO provider error: {error:?}");
        AuthError::DbConflict
    })?;

    app_state
        .refresh_oidc_client(&provider)
        .await
        .map_err(|error| {
            eprintln!("OIDC provider cache refresh failed: {error:?}");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    Ok((
        StatusCode::CREATED,
        Json(provider_response(&app_state, model, true)),
    ))
}

#[utoipa::path(
    get,
    path = "/admin/sso-providers/{provider_id}",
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
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            claims.user_id,
            PERMISSION_SSO_PROVIDERS_VIEW,
            None,
            PermissionScopeMode::RequireOrgWide,
            Some(provider_id),
        )
        .await?;
    let manages = authz
        .holds_org_wide(claims.user_id, PERMISSION_SSO_PROVIDERS_MANAGE)
        .await?;
    let model = sso_providers::Entity::find_by_id(provider_id)
        .one(&app_state.database)
        .await
        .map_err(|e| {
            eprintln!("Db get all error: {}", e);
            AuthError::DbTimeout
        })?;
    let response = model
        .map(|model| {
            let editable = is_editable(&model.provider);
            let configuration = configuration_from_model(&model);
            SsoProviderEditable {
                id: model.id,
                provider: EditableField {
                    editable,
                    value: model.provider,
                },
                name: EditableField {
                    editable,
                    value: model.name,
                },
                tenant_id: model.tenant_id.map(|t_id| EditableField {
                    editable: !model.use_grengin_proxy,
                    value: t_id,
                }),
                redirect_url: EditableField {
                    editable,
                    value: model.redirect_url,
                },
                client_id: EditableField {
                    editable: true,
                    value: model.client_id,
                },
                client_secret: Some(EditableField {
                    editable: true,
                    value: client_secret_preview(&app_state, model.client_secret, manages),
                }),
                issuer_url: EditableField {
                    editable,
                    value: model.issuer_url,
                },
                allowed_domains: model.allowed_domains,
                is_enabled: model.is_enabled,
                use_grengin_proxy: model.use_grengin_proxy,
                jit_provisioning: model.jit_provisioning,
                configuration,
                created_at: model.created_at,
                updated_at: model.updated_at,
            }
        })
        .ok_or(AuthError::ResourceNotFound)?;
    Ok((StatusCode::OK, Json(response)))
}

#[utoipa::path(
    post,
    path = "/admin/sso-providers/{provider_id}/validate",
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
    Json(req): Json<SsoProviderValidationRequest>,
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
    description = "Updates a provider. `use_grengin_proxy: true` puts Google or Azure on the Grengin SSO proxy (no validation token; the proxy is checked server-side). `use_grengin_proxy: false` takes it off: with a new `client_id` and `client_secret` (plus a validation token) it signs in directly, otherwise it is disabled and its credentials cleared. Omitting the field keeps the current mode.",
    responses(
       (status = 200, body = SsoProvider),
       (status = 400, content_type = "application/json", body = Error, description = "Proxy requested for a provider other than Google or Azure (code=6200), or a field that conflicts with the requested mode (code=6307, `field` names it)"),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 409, content_type = "application/json", body = Error, description = "Change would leave no administrator able to sign in (code=6403)"),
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
    let model = locked.find(provider_id).ok_or(AuthError::DbNotFound)?;
    let change = ProxyModeChange::for_update(&model, &req)?;
    let active_model = match change {
        ProxyModeChange::Proxy => proxy_update(&app_state, model, req).await?,
        ProxyModeChange::Disable => disable_proxy_update(model, req)?,
        ProxyModeChange::StayDirect | ProxyModeChange::LeaveForDirect => {
            direct_update(&app_state, claims.user_id, provider_id, model, req, change)?
        }
    };
    let updated_model = active_model
        .update(locked.transaction())
        .await
        .map_err(|e| {
            eprintln!("Db update error {:?}", e);
            AuthError::DbTimeout
        })?;
    locked
        .commit(&app_state, ProviderChange::Replace(&updated_model))
        .await?;
    let response = provider_response(&app_state, updated_model, true);
    Ok((StatusCode::OK, Json(response)))
}

// ─── Grengin SSO Proxy ────────────────────────────────────────────────────────

#[utoipa::path(
    post,
    path = "/admin/sso-providers/{provider_id}/quick-setup/validate",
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
