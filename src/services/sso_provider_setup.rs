// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, IntoActiveModel, QueryFilter,
};
use uuid::Uuid;

use crate::{
    auth::{
        encryption::{decrypt_key, encrypt_key},
        error::AuthError,
        permissions::{PERMISSION_SSO_PROVIDERS_MANAGE, PERMISSION_SSO_PROVIDERS_VIEW},
        provider_config::{
            EmailLinkingMode, OidcProviderConfiguration, PkceMode, normalize_issuer_url,
            normalize_provider_slug, validate_issuer_url_for_provider,
            validate_redirect_url_for_provider,
        },
        sso_provider::is_editable,
    },
    dto::admin_sso_providers::{
        DeploymentType, EditableField, SsoCallbackUrl, SsoCallbackUrlQuery, SsoProvider,
        SsoProviderCatalog, SsoProviderCatalogEntry, SsoProviderCreate, SsoProviderEditable,
        SsoProviderGroup, SsoProviderHealth, SsoProviderStatus, SsoProviderUpdate,
    },
    models::{sso_provider_health, sso_providers},
    services::{
        authorization::{AuthorizationService, PermissionScopeMode},
        grengin_grant::GrenginGrant,
        sso_provider_change::{LockedSsoProviders, ProviderChange},
        sso_provider_health::{HealthInputs, load_health, provider_health},
        sso_provider_update::{
            ProxyModeChange, client_secret_preview, direct_update, disable_proxy_update,
            proxy_update,
        },
        sso_seed::EMPTY_VALUE,
        sso_validation::{
            new_provider_redirect_url, normalize_allowed_domains, resolve_redirect_url,
            secret_destination_changed, workspace_redirect_url,
        },
    },
    state::{HIDDEN_SECRET, SharedState},
};

struct CatalogTemplate {
    provider: &'static str,
    name: &'static str,
    group: SsoProviderGroup,
    description: &'static str,
    coming_soon: bool,
    required_fields: &'static [&'static str],
    issuer_url: Option<&'static str>,
}

const DIRECT_FIELDS: &[&str] = &["client_id", "client_secret"];
const ISSUER_FIELDS: &[&str] = &["issuer_url", "client_id", "client_secret"];

const CATALOG: [CatalogTemplate; 7] = [
    CatalogTemplate {
        provider: "google",
        name: "Google",
        group: SsoProviderGroup::ViaGrengin,
        description: "Sign in with Google through Grengin's app; no Google Cloud setup.",
        coming_soon: false,
        required_fields: &[],
        issuer_url: None,
    },
    CatalogTemplate {
        provider: "azure",
        name: "Microsoft",
        group: SsoProviderGroup::ViaGrengin,
        description: "Sign in with Microsoft through Grengin's app; no Entra app registration.",
        coming_soon: false,
        required_fields: &[],
        issuer_url: None,
    },
    CatalogTemplate {
        provider: "google",
        name: "Google",
        group: SsoProviderGroup::Direct,
        description: "Your own Google Cloud OAuth client.",
        coming_soon: false,
        required_fields: DIRECT_FIELDS,
        issuer_url: Some("https://accounts.google.com"),
    },
    CatalogTemplate {
        provider: "azure",
        name: "Microsoft",
        group: SsoProviderGroup::Direct,
        description: "Your own Microsoft Entra app registration.",
        coming_soon: false,
        required_fields: &["tenant_id", "client_id", "client_secret"],
        issuer_url: None,
    },
    CatalogTemplate {
        provider: "keycloak",
        name: "Keycloak",
        group: SsoProviderGroup::Direct,
        description: "A Keycloak realm: paste the realm URL or its OpenID discovery URL.",
        coming_soon: false,
        required_fields: ISSUER_FIELDS,
        issuer_url: None,
    },
    CatalogTemplate {
        provider: "oidc",
        name: "OpenID Connect",
        group: SsoProviderGroup::Direct,
        description: "Any OpenID Connect provider (Okta, Auth0, Authentik…) by issuer or discovery URL.",
        coming_soon: false,
        required_fields: ISSUER_FIELDS,
        issuer_url: None,
    },
    CatalogTemplate {
        provider: "saml",
        name: "SAML",
        group: SsoProviderGroup::Direct,
        description: "SAML 2.0 identity providers.",
        coming_soon: true,
        required_fields: &[],
        issuer_url: None,
    },
];

pub async fn list_providers(
    app_state: &SharedState,
    user_id: Uuid,
) -> Result<Vec<SsoProvider>, AuthError> {
    let manages = can_view(app_state, user_id, None).await?;
    let models = sso_providers::Entity::find()
        .all(&app_state.database)
        .await
        .map_err(db_error)?;
    let views = ProviderViews::load(app_state, manages).await?;
    Ok(models
        .into_iter()
        .map(|model| views.summary(app_state, model))
        .collect())
}

pub async fn provider_detail(
    app_state: &SharedState,
    user_id: Uuid,
    provider_id: Uuid,
) -> Result<SsoProviderEditable, AuthError> {
    let manages = can_view(app_state, user_id, Some(provider_id)).await?;
    let model = sso_providers::Entity::find_by_id(provider_id)
        .one(&app_state.database)
        .await
        .map_err(db_error)?
        .ok_or(AuthError::ResourceNotFound)?;
    let views = ProviderViews::load(app_state, manages).await?;
    Ok(views.editable(app_state, model))
}

pub async fn create_provider(
    app_state: &SharedState,
    user_id: Uuid,
    req: SsoProviderCreate,
) -> Result<SsoProvider, AuthError> {
    require_manage(app_state, user_id, None).await?;
    let provider =
        normalize_provider_slug(&req.provider).map_err(|_| AuthError::InvalidProvider {
            provider: Some(req.provider.clone()),
        })?;
    let invalid_provider = || AuthError::InvalidProvider {
        provider: Some(provider.clone()),
    };
    let tenant_id = given(req.tenant_id);
    let issuer_url = given(req.issuer_url)
        .map(|issuer_url| normalize_issuer_url(&issuer_url))
        .or_else(|| default_issuer_url(&provider, tenant_id.as_deref()));
    if let Some(issuer_url) = &issuer_url {
        validate_issuer_url_for_provider(&provider, issuer_url).map_err(|_| invalid_provider())?;
    }
    let redirect_url = new_provider_redirect_url(
        &provider,
        given(req.redirect_url).as_ref(),
        given(req.frontend_hosted_url).as_ref(),
    )?;
    let mut configuration = req.configuration;
    apply_setup_options(
        &provider,
        &mut configuration,
        req.use_pkce,
        req.link_by_verified_email,
    )?;
    configuration
        .validate_for_provider(&provider)
        .map_err(|_| invalid_provider())?;
    let name = given(req.name).unwrap_or_else(|| catalog_name(&provider).to_string());
    let client_id = given(req.client_id);
    let client_secret = given(req.client_secret);
    let missing = SetupFields {
        provider: &provider,
        name: &name,
        client_id: client_id.as_deref().unwrap_or_default(),
        has_client_secret: client_secret.is_some(),
        issuer_url: issuer_url.as_deref().unwrap_or_default(),
        redirect_url: &redirect_url,
    }
    .missing();
    if !req.save_as_draft && !missing.is_empty() {
        return Err(AuthError::SsoProviderSetupIncomplete { missing });
    }

    let exists = sso_providers::Entity::find()
        .filter(sso_providers::Column::Provider.eq(&provider))
        .one(&app_state.database)
        .await
        .map_err(db_error)?
        .is_some();
    if exists {
        return Err(AuthError::DbConflict);
    }
    let client_secret = match client_secret {
        Some(secret) => encrypt_key(&app_state.settings.auth.app_key, secret.as_bytes())
            .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?,
        None => EMPTY_VALUE.to_string(),
    };
    let now = Utc::now();
    let model = sso_providers::ActiveModel {
        id: Set(Uuid::new_v4()),
        provider: Set(provider.clone()),
        name: Set(name),
        tenant_id: Set(tenant_id),
        client_id: Set(client_id.unwrap_or_else(|| EMPTY_VALUE.to_string())),
        client_secret: Set(client_secret),
        issuer_url: Set(issuer_url.unwrap_or_default()),
        redirect_url: Set(redirect_url),
        allowed_domains: Set(normalize_allowed_domains(&req.allowed_domains)),
        is_enabled: Set(false),
        is_default: Set(false),
        use_grengin_proxy: Set(false),
        jit_provisioning: Set(req.jit_provisioning),
        configuration: Set(Some(
            serde_json::to_value(configuration)
                .map_err(|_| AuthError::InvalidCallbackParameters)?,
        )),
        created_at: Set(now),
        updated_at: Set(now),
        bootstrapped_at: Set(Some(now)),
        client_secret_expires_at: Set(req.client_secret_expires_at),
    }
    .insert(&app_state.database)
    .await
    .map_err(|error| {
        eprintln!("DB insert SSO provider error: {error:?}");
        AuthError::DbConflict
    })?;

    // A draft can't build a client yet; enabling it later builds one under the provider lock.
    if missing.is_empty() {
        app_state
            .refresh_oidc_client(&provider)
            .await
            .map_err(|error| {
                eprintln!("OIDC provider cache refresh failed: {error:?}");
                AuthError::ServiceTemporarilyUnavailable
            })?;
    }
    let views = ProviderViews::load(app_state, true).await?;
    Ok(views.summary(app_state, model))
}

pub async fn update_provider(
    app_state: &SharedState,
    user_id: Uuid,
    provider_id: Uuid,
    mut req: SsoProviderUpdate,
) -> Result<SsoProvider, AuthError> {
    require_manage(app_state, user_id, Some(provider_id)).await?;
    let locked = LockedSsoProviders::lock(app_state).await?;
    let model = locked.find(provider_id).ok_or(AuthError::DbNotFound)?;
    fold_setup_options(
        &model,
        req.provider.as_ref(),
        &mut req.configuration,
        req.use_pkce,
        req.link_by_verified_email,
    )?;
    let active_model = if req.save_as_draft {
        draft_update(app_state, model, req)?
    } else {
        let change = ProxyModeChange::for_update(&model, &req)?;
        match change {
            ProxyModeChange::Proxy => proxy_update(app_state, model, req).await?,
            ProxyModeChange::Disable => disable_proxy_update(model, req)?,
            ProxyModeChange::StayDirect | ProxyModeChange::LeaveForDirect => {
                ensure_complete_for_enabling(app_state, &model, &req)?;
                direct_update(app_state, user_id, provider_id, model, req, change)?
            }
        }
    };
    let updated_model = active_model
        .update(locked.transaction())
        .await
        .map_err(db_error)?;
    locked
        .commit(app_state, ProviderChange::Replace(&updated_model))
        .await?;
    let views = ProviderViews::load(app_state, true).await?;
    Ok(views.summary(app_state, updated_model))
}

pub async fn provider_catalog(
    app_state: &SharedState,
    user_id: Uuid,
) -> Result<SsoProviderCatalog, AuthError> {
    can_view(app_state, user_id, None).await?;
    let models = sso_providers::Entity::find()
        .all(&app_state.database)
        .await
        .map_err(db_error)?;
    let deployment_type = match GrenginGrant::has_managed_attachment() {
        Ok(true) => DeploymentType::Cloud,
        Ok(false) => DeploymentType::SelfHosted,
        Err(error) => {
            eprintln!("Managed attachment check failed; reporting self-hosted: {error}");
            DeploymentType::SelfHosted
        }
    };
    // An instance already on the proxy keeps seeing it, wherever it runs.
    let grengin_proxy_available = deployment_type == DeploymentType::Cloud
        || models.iter().any(|model| model.use_grengin_proxy);
    let ids: HashMap<&str, Uuid> = models
        .iter()
        .map(|model| (model.provider.as_str(), model.id))
        .collect();
    let providers = CATALOG
        .iter()
        .map(|template| SsoProviderCatalogEntry {
            provider: template.provider.to_string(),
            name: template.name.to_string(),
            group: template.group,
            description: template.description.to_string(),
            coming_soon: template.coming_soon,
            required_fields: template
                .required_fields
                .iter()
                .map(|field| field.to_string())
                .collect(),
            issuer_url: template.issuer_url.map(str::to_string),
            redirect_url: (!template.coming_soon)
                .then(|| workspace_redirect_url(template.provider)),
            provider_id: ids.get(template.provider).copied(),
        })
        .collect();
    Ok(SsoProviderCatalog {
        deployment_type,
        grengin_proxy_available,
        providers,
    })
}

pub async fn callback_url(
    app_state: &SharedState,
    user_id: Uuid,
    query: SsoCallbackUrlQuery,
) -> Result<SsoCallbackUrl, AuthError> {
    can_view(app_state, user_id, None).await?;
    let provider =
        normalize_provider_slug(&query.provider).map_err(|_| AuthError::InvalidProvider {
            provider: Some(query.provider.clone()),
        })?;
    let redirect_url =
        new_provider_redirect_url(&provider, None, given(query.frontend_hosted_url).as_ref())?;
    Ok(SsoCallbackUrl {
        provider,
        redirect_url,
    })
}

// `use_pkce` and `link_by_verified_email` are views of the stored configuration; folding them in
// keeps one source of truth and makes them part of the validated configuration hash. An unchanged
// value adds nothing, so echoing them back never counts as a configuration change.
pub fn fold_setup_options(
    model: &sso_providers::Model,
    provider: Option<&String>,
    configuration: &mut Option<OidcProviderConfiguration>,
    use_pkce: Option<bool>,
    link_by_verified_email: Option<bool>,
) -> Result<(), AuthError> {
    if use_pkce.is_none() && link_by_verified_email.is_none() {
        return Ok(());
    }
    let provider = provider
        .map(|provider| provider.trim().to_ascii_lowercase())
        .unwrap_or_else(|| model.provider.clone());
    let stored = configuration_from_model(model);
    let mut folded = configuration.clone().unwrap_or_else(|| stored.clone());
    apply_setup_options(&provider, &mut folded, use_pkce, link_by_verified_email)?;
    if configuration.is_some() || folded != stored {
        *configuration = Some(folded);
    }
    Ok(())
}

// PKCE stays mandatory wherever the provider supports it; Apple's token endpoint refuses it.
fn apply_setup_options(
    provider: &str,
    configuration: &mut OidcProviderConfiguration,
    use_pkce: Option<bool>,
    link_by_verified_email: Option<bool>,
) -> Result<(), AuthError> {
    if let Some(use_pkce) = use_pkce {
        if use_pkce == provider.eq_ignore_ascii_case("apple") {
            return Err(AuthError::InvalidRequest { field: "use_pkce" });
        }
        configuration.pkce = if use_pkce {
            PkceMode::S256
        } else {
            PkceMode::Disabled
        };
    }
    if let Some(link) = link_by_verified_email {
        configuration.email_linking = if link {
            EmailLinkingMode::VerifiedEmail
        } else {
            EmailLinkingMode::Disabled
        };
    }
    Ok(())
}

// A draft keeps whatever was sent, complete or not, and stays disabled: enabling it later goes
// through the ordinary update, which validates the whole configuration first.
fn draft_update(
    app_state: &SharedState,
    model: sso_providers::Model,
    req: SsoProviderUpdate,
) -> Result<sso_providers::ActiveModel, AuthError> {
    let refused = |field| Err(AuthError::InvalidRequest { field });
    if model.is_enabled {
        return refused("save_as_draft");
    }
    if req.is_enabled == Some(true) {
        return refused("is_enabled");
    }
    if model.use_grengin_proxy || req.use_grengin_proxy.is_some() {
        return refused("use_grengin_proxy");
    }
    if req
        .provider
        .as_deref()
        .is_some_and(|provider| provider.trim().to_ascii_lowercase() != model.provider)
    {
        return refused("provider");
    }
    let provider = model.provider.clone();
    let tenant_id = match req.tenant_id {
        Some(tenant_id) => given(Some(tenant_id)),
        None => model.tenant_id.clone(),
    };
    // An issuer nobody entered follows the tenant: an Azure draft often gets its tenant later.
    let follows_tenant = model.issuer_url.is_empty()
        || default_issuer_url(&provider, model.tenant_id.as_deref()).as_ref()
            == Some(&model.issuer_url);
    let issuer_url = match req.issuer_url {
        Some(issuer_url) => normalize_issuer_url(&issuer_url),
        None if follows_tenant => default_issuer_url(&provider, tenant_id.as_deref())
            .unwrap_or_else(|| model.issuer_url.clone()),
        None => model.issuer_url.clone(),
    };
    if !issuer_url.is_empty() {
        validate_issuer_url_for_provider(&provider, &issuer_url).map_err(|_| {
            AuthError::InvalidProvider {
                provider: Some(provider.clone()),
            }
        })?;
    }
    // Apple's callback can't be derived from the frontend, so the stored one stays.
    let redirect_url = if req.redirect_url.is_some() || req.frontend_hosted_url.is_some() {
        let stored = if blank(&model.redirect_url) {
            workspace_redirect_url(&provider)
        } else {
            model.redirect_url.clone()
        };
        resolve_redirect_url(
            &provider,
            given(req.redirect_url).as_ref(),
            given(req.frontend_hosted_url).as_ref(),
            &stored,
        )?
    } else {
        model.redirect_url.clone()
    };
    if let Some(configuration) = &req.configuration {
        configuration
            .validate_for_provider(&provider)
            .map_err(|_| AuthError::InvalidProvider {
                provider: Some(provider.clone()),
            })?;
    }
    let effective_configuration = req
        .configuration
        .clone()
        .unwrap_or_else(|| configuration_from_model(&model));
    let new_secret = given(req.client_secret);
    // A stored secret never follows the provider to a new destination (see build_draft_config).
    let drops_secret = new_secret.is_none()
        && secret_destination_changed(
            &model,
            &provider,
            &tenant_id,
            &issuer_url,
            &effective_configuration,
        );

    let mut active = model.into_active_model();
    active.tenant_id = Set(tenant_id);
    active.issuer_url = Set(issuer_url);
    active.redirect_url = Set(redirect_url);
    if let Some(name) = given(req.name) {
        active.name = Set(name);
    }
    if let Some(client_id) = req.client_id {
        active.client_id = Set(given(Some(client_id)).unwrap_or_else(|| EMPTY_VALUE.to_string()));
    }
    if let Some(allowed_domains) = req.allowed_domains {
        active.allowed_domains = Set(normalize_allowed_domains(&allowed_domains));
    }
    if let Some(jit_provisioning) = req.jit_provisioning {
        active.jit_provisioning = Set(jit_provisioning);
    }
    if let Some(configuration) = req.configuration {
        active.configuration = Set(Some(
            serde_json::to_value(configuration)
                .map_err(|_| AuthError::InvalidCallbackParameters)?,
        ));
    }
    let replaces_secret = new_secret.is_some() || drops_secret;
    match new_secret {
        Some(secret) => {
            active.client_secret = Set(encrypt_key(
                &app_state.settings.auth.app_key,
                secret.as_bytes(),
            )
            .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?);
        }
        None if drops_secret => active.client_secret = Set(EMPTY_VALUE.to_string()),
        None => {}
    }
    match req.client_secret_expires_at {
        Some(expires_at) => active.client_secret_expires_at = Set(expires_at),
        None if replaces_secret => active.client_secret_expires_at = Set(None),
        None => {}
    }
    active.updated_at = Set(Utc::now());
    Ok(active)
}

fn ensure_complete_for_enabling(
    app_state: &SharedState,
    model: &sso_providers::Model,
    req: &SsoProviderUpdate,
) -> Result<(), AuthError> {
    if req.is_enabled != Some(true) || model.is_enabled {
        return Ok(());
    }
    let provider = req
        .provider
        .as_deref()
        .map(|provider| provider.trim().to_ascii_lowercase())
        .unwrap_or_else(|| model.provider.clone());
    let issuer_url = req
        .issuer_url
        .as_deref()
        .map(normalize_issuer_url)
        .unwrap_or_else(|| model.issuer_url.clone());
    let redirect_url = if req.redirect_url.is_some() || req.frontend_hosted_url.is_some() {
        resolve_redirect_url(
            &provider,
            req.redirect_url.as_ref(),
            req.frontend_hosted_url.as_ref(),
            &model.redirect_url,
        )
        .unwrap_or_default()
    } else {
        model.redirect_url.clone()
    };
    let has_client_secret = match req.client_secret.as_deref() {
        Some(secret) => !blank(secret),
        None => stored_secret_present(app_state, &model.client_secret),
    };
    let missing = SetupFields {
        provider: &provider,
        name: req.name.as_deref().unwrap_or(&model.name),
        client_id: req.client_id.as_deref().unwrap_or(&model.client_id),
        has_client_secret,
        issuer_url: &issuer_url,
        redirect_url: &redirect_url,
    }
    .missing();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(AuthError::SsoProviderSetupIncomplete { missing })
    }
}

struct SetupFields<'a> {
    provider: &'a str,
    name: &'a str,
    client_id: &'a str,
    has_client_secret: bool,
    issuer_url: &'a str,
    redirect_url: &'a str,
}

impl SetupFields<'_> {
    fn missing(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if blank(self.name) {
            missing.push("name");
        }
        if blank(self.client_id) {
            missing.push("client_id");
        }
        if !self.has_client_secret {
            missing.push("client_secret");
        }
        if validate_issuer_url_for_provider(self.provider, self.issuer_url).is_err() {
            missing.push("issuer_url");
        }
        if validate_redirect_url_for_provider(self.provider, self.redirect_url).is_err() {
            missing.push("redirect_url");
        }
        missing
    }
}

fn missing_fields(app_state: &SharedState, model: &sso_providers::Model) -> Vec<&'static str> {
    if model.use_grengin_proxy {
        return Vec::new();
    }
    SetupFields {
        provider: &model.provider,
        name: &model.name,
        client_id: &model.client_id,
        has_client_secret: stored_secret_present(app_state, &model.client_secret),
        issuer_url: &model.issuer_url,
        redirect_url: &model.redirect_url,
    }
    .missing()
}

fn provider_status(model: &sso_providers::Model, missing: &[&str]) -> SsoProviderStatus {
    if model.is_enabled {
        SsoProviderStatus::Active
    } else if missing.is_empty() {
        SsoProviderStatus::Configured
    } else {
        SsoProviderStatus::Draft
    }
}

struct Setup {
    status: SsoProviderStatus,
    missing_fields: Vec<String>,
    health: SsoProviderHealth,
    use_pkce: bool,
    link_by_verified_email: bool,
    configuration: OidcProviderConfiguration,
}

struct ProviderViews {
    manages: bool,
    health: HashMap<Uuid, sso_provider_health::Model>,
    loaded: HashSet<String>,
    now: DateTime<Utc>,
}

impl ProviderViews {
    async fn load(app_state: &SharedState, manages: bool) -> Result<Self, AuthError> {
        Ok(Self {
            manages,
            health: load_health(&app_state.database).await.map_err(db_error)?,
            loaded: app_state.loaded_enabled_oidc_providers().await,
            now: Utc::now(),
        })
    }

    fn setup(&self, app_state: &SharedState, model: &sso_providers::Model) -> Setup {
        let missing = missing_fields(app_state, model);
        let mut configuration = configuration_from_model(model);
        if !self.manages {
            hide_configured_secrets(&mut configuration);
        }
        let health = provider_health(HealthInputs {
            provider: model,
            recorded: self.health.get(&model.id),
            setup_complete: missing.is_empty(),
            loaded: self
                .loaded
                .contains(&model.provider.trim().to_ascii_lowercase()),
            now: self.now,
        });
        Setup {
            status: provider_status(model, &missing),
            missing_fields: missing.into_iter().map(str::to_string).collect(),
            health,
            use_pkce: configuration.pkce == PkceMode::S256,
            link_by_verified_email: configuration.email_linking == EmailLinkingMode::VerifiedEmail,
            configuration,
        }
    }

    fn summary(&self, app_state: &SharedState, model: sso_providers::Model) -> SsoProvider {
        let setup = self.setup(app_state, &model);
        SsoProvider {
            id: model.id,
            redirect_url: model.redirect_url,
            provider: model.provider,
            name: model.name,
            client_id: model.client_id,
            client_secret: client_secret_preview(app_state, model.client_secret, self.manages),
            issuer_url: model.issuer_url,
            tenant_id: model.tenant_id,
            allowed_domains: model.allowed_domains,
            is_enabled: model.is_enabled,
            use_grengin_proxy: model.use_grengin_proxy,
            jit_provisioning: model.jit_provisioning,
            configuration: setup.configuration,
            status: setup.status,
            missing_fields: setup.missing_fields,
            health: setup.health,
            use_pkce: setup.use_pkce,
            link_by_verified_email: setup.link_by_verified_email,
            client_secret_expires_at: model.client_secret_expires_at,
            created_at: model.created_at,
            updated_at: model.updated_at,
        }
    }

    fn editable(
        &self,
        app_state: &SharedState,
        model: sso_providers::Model,
    ) -> SsoProviderEditable {
        let setup = self.setup(app_state, &model);
        let editable = is_editable(&model.provider);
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
            tenant_id: model.tenant_id.map(|tenant_id| EditableField {
                editable: !model.use_grengin_proxy,
                value: tenant_id,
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
                value: client_secret_preview(app_state, model.client_secret, self.manages),
            }),
            issuer_url: EditableField {
                editable,
                value: model.issuer_url,
            },
            allowed_domains: model.allowed_domains,
            is_enabled: model.is_enabled,
            use_grengin_proxy: model.use_grengin_proxy,
            jit_provisioning: model.jit_provisioning,
            configuration: setup.configuration,
            status: setup.status,
            missing_fields: setup.missing_fields,
            health: setup.health,
            use_pkce: setup.use_pkce,
            link_by_verified_email: setup.link_by_verified_email,
            client_secret_expires_at: model.client_secret_expires_at,
            created_at: model.created_at,
            updated_at: model.updated_at,
        }
    }
}

// A custom OAuth2 provider may need an API key in a header or an authorization parameter.
fn hide_configured_secrets(configuration: &mut OidcProviderConfiguration) {
    let headers = configuration
        .oauth2
        .iter_mut()
        .flat_map(|profile| profile.api_headers.values_mut());
    for value in configuration
        .authorization_params
        .values_mut()
        .chain(headers)
    {
        *value = HIDDEN_SECRET.to_string();
    }
}

fn configuration_from_model(model: &sso_providers::Model) -> OidcProviderConfiguration {
    OidcProviderConfiguration::from_value_for_provider(
        model.configuration.as_ref(),
        &model.provider,
    )
    .unwrap_or_default()
}

pub fn default_issuer_url(provider: &str, tenant_id: Option<&str>) -> Option<String> {
    match provider {
        "google" => Some("https://accounts.google.com".to_string()),
        "azure" => {
            tenant_id.map(|tenant| format!("https://login.microsoftonline.com/{tenant}/v2.0"))
        }
        "apple" => Some("https://appleid.apple.com".to_string()),
        _ => None,
    }
}

fn catalog_name(provider: &str) -> &str {
    CATALOG
        .iter()
        .find(|template| {
            template.provider == provider && template.group == SsoProviderGroup::Direct
        })
        .map_or(provider, |template| template.name)
}

fn given(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn blank(value: &str) -> bool {
    let value = value.trim();
    value.is_empty() || value == EMPTY_VALUE
}

fn stored_secret_present(app_state: &SharedState, stored: &str) -> bool {
    decrypt_key(&app_state.settings.auth.app_key, stored).is_ok_and(|secret| !blank(&secret))
}

// Returns whether the caller also manages providers, which decides how much of a secret it sees.
async fn can_view(
    app_state: &SharedState,
    user_id: Uuid,
    provider_id: Option<Uuid>,
) -> Result<bool, AuthError> {
    let authz = AuthorizationService::new(&app_state.database);
    authz
        .ensure_permission(
            user_id,
            PERMISSION_SSO_PROVIDERS_VIEW,
            None,
            PermissionScopeMode::RequireOrgWide,
            provider_id,
        )
        .await?;
    authz
        .holds_org_wide(user_id, PERMISSION_SSO_PROVIDERS_MANAGE)
        .await
}

async fn require_manage(
    app_state: &SharedState,
    user_id: Uuid,
    provider_id: Option<Uuid>,
) -> Result<(), AuthError> {
    AuthorizationService::new(&app_state.database)
        .ensure_permission(
            user_id,
            PERMISSION_SSO_PROVIDERS_MANAGE,
            None,
            PermissionScopeMode::RequireOrgWide,
            provider_id,
        )
        .await
}

fn db_error(error: sea_orm::DbErr) -> AuthError {
    eprintln!("SSO provider database error: {error}");
    AuthError::DbTimeout
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configuration() -> OidcProviderConfiguration {
        OidcProviderConfiguration::default()
    }

    #[test]
    fn a_viewer_sees_which_secrets_are_configured_but_not_their_values() {
        let mut configuration = OidcProviderConfiguration {
            authorization_params: [("audience".to_string(), "s3cret".to_string())].into(),
            oauth2: Some(
                serde_json::from_value(serde_json::json!({
                    "authorizationUrl": "https://idp.example/authorize",
                    "tokenUrl": "https://idp.example/token",
                    "apiHeaders": {"X-Api-Key": "s3cret"},
                    "profile": {"url": "https://idp.example/me", "subject": "/id", "email": "/email"},
                    "verifiedEmails": {"url": "https://idp.example/emails", "address": "/email",
                                       "verified": "/verified", "primary": "/primary"},
                }))
                .expect("profile"),
            ),
            ..configuration()
        };
        hide_configured_secrets(&mut configuration);
        let shown = serde_json::to_string(&configuration).expect("serialized");
        assert!(!shown.contains("s3cret"), "{shown}");
        assert_eq!(
            configuration.authorization_params["audience"],
            HIDDEN_SECRET
        );
        assert_eq!(
            configuration.oauth2.expect("profile").api_headers["X-Api-Key"],
            HIDDEN_SECRET
        );
    }

    #[test]
    fn pkce_stays_on_except_where_the_provider_refuses_it() {
        let mut keycloak = configuration();
        assert!(matches!(
            apply_setup_options("keycloak", &mut keycloak, Some(false), None),
            Err(AuthError::InvalidRequest { field: "use_pkce" })
        ));
        apply_setup_options("keycloak", &mut keycloak, Some(true), Some(false)).unwrap();
        assert_eq!(keycloak.pkce, PkceMode::S256);
        assert_eq!(keycloak.email_linking, EmailLinkingMode::Disabled);

        let mut apple = configuration();
        assert!(apply_setup_options("apple", &mut apple, Some(true), None).is_err());
        apply_setup_options("apple", &mut apple, Some(false), None).unwrap();
        assert_eq!(apple.pkce, PkceMode::Disabled);
    }

    #[test]
    fn echoed_options_are_not_a_configuration_change() {
        let now = Utc::now();
        let model = sso_providers::Model {
            id: Uuid::new_v4(),
            provider: "google".to_string(),
            name: "Google".to_string(),
            tenant_id: None,
            client_id: "client".to_string(),
            client_secret: "encrypted".to_string(),
            issuer_url: "https://accounts.google.com".to_string(),
            redirect_url: "https://chat.example.com/auth/google/callback".to_string(),
            allowed_domains: Vec::new(),
            is_enabled: true,
            is_default: false,
            use_grengin_proxy: true,
            jit_provisioning: true,
            configuration: None,
            created_at: now,
            updated_at: now,
            bootstrapped_at: None,
            client_secret_expires_at: None,
        };
        let mut configuration = None;
        fold_setup_options(&model, None, &mut configuration, Some(true), Some(true)).unwrap();
        assert_eq!(configuration, None);
        fold_setup_options(&model, None, &mut configuration, None, Some(false)).unwrap();
        assert_eq!(
            configuration.map(|configuration| configuration.email_linking),
            Some(EmailLinkingMode::Disabled)
        );
    }

    #[test]
    fn missing_fields_name_what_sign_in_still_needs() {
        let complete = SetupFields {
            provider: "keycloak",
            name: "Keycloak",
            client_id: "grengin",
            has_client_secret: true,
            issuer_url: "https://id.example.com/realms/acme",
            redirect_url: "https://chat.example.com/auth/keycloak/callback",
        };
        assert!(complete.missing().is_empty());
        let draft = SetupFields {
            client_id: EMPTY_VALUE,
            has_client_secret: false,
            issuer_url: "",
            ..complete
        };
        assert_eq!(
            draft.missing(),
            vec!["client_id", "client_secret", "issuer_url"]
        );
    }

    #[test]
    fn the_catalog_names_each_provider_once_per_group() {
        let mut seen = HashSet::new();
        for template in &CATALOG {
            assert!(
                seen.insert((
                    template.provider,
                    template.group == SsoProviderGroup::Direct
                )),
                "{} listed twice",
                template.provider
            );
            assert!(normalize_provider_slug(template.provider).is_ok());
        }
        assert_eq!(catalog_name("keycloak"), "Keycloak");
        assert_eq!(catalog_name("acme-sso"), "acme-sso");
    }
}
