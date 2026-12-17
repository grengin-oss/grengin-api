// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{
        azure::{
            AzureMultitenantValidation, AzureOidcClient, azure_email_domain_owner_verified,
            azure_id_token_user_ids, build_azure_public_client, invalidate_azure_multitenant_cache,
            validate_azure_multitenant_id_token,
        },
        claims::{ACCESS_TOKEN_TTL_SECS, Claiming as _, Claims, RefreshClaims},
        error::AuthError,
        identity::VerifiedIdentity,
        oauth2_identity::OAuth2AdapterError,
        permissions::{ROLE_SUPER_ADMIN, ROLE_USER},
        provider_config::EmailLinkingMode,
    },
    config::setting::OidcClient,
    dto::{
        auth::{AuthToken, TokenType, User},
        oauth::{AuthCallback, AuthProvider, CallbackExchangeMode},
    },
    models::{
        oauth_sessions, roles, user_role_assignments,
        users::{self, MicrosoftIds, TourGuideMetadata, UserStatus},
    },
    services::{
        ai_engine_defaults::GatewayStarter, authorization::AuthorizationService,
        oidc_proxy::verify_proxy_assertion, owner_bootstrap::lock_first_user_bootstrap,
    },
    state::{AuthProtocolClient, SharedState},
    utils::uri::{is_azure_mobile_redirect_uri, origin_from_url},
};
use axum::{Json, http::StatusCode};
use chrono::Utc;
use openidconnect::{
    AuthorizationCode, ClaimsVerificationError, Nonce, PkceCodeVerifier, RedirectUrl,
    core::{CoreIdToken, CoreIdTokenClaims, CoreUserInfoClaims},
};
use openidconnect::{OAuth2TokenResponse, TokenResponse as OidcTokenResponse};
use sea_orm::sea_query::{Expr, Func, SimpleExpr};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait,
    DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, Select, TransactionTrait,
};
use serde::Deserialize;
use std::borrow::Cow;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppleCallbackUser {
    name: Option<AppleCallbackName>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppleCallbackName {
    first_name: Option<String>,
    last_name: Option<String>,
}

fn clean_apple_name_part(value: Option<String>) -> Option<String> {
    let value = value?.trim().to_string();
    if value.is_empty()
        || value.chars().count() > 100
        || value
            .chars()
            .any(|character| character.is_control() || matches!(character, '<' | '>' | '&'))
    {
        return None;
    }
    Some(value)
}

fn apple_callback_display_name(value: Option<&str>) -> Option<String> {
    let value = value?;
    if value.len() > 4096 {
        return None;
    }
    let user: AppleCallbackUser = serde_json::from_str(value).ok()?;
    let name = user.name?;
    let parts = [
        clean_apple_name_part(name.first_name),
        clean_apple_name_part(name.last_name),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    (!parts.is_empty()).then(|| parts.join(" "))
}

pub async fn build_azure_public_client_for_redirect(
    app_state: &SharedState,
    redirect_uri: &str,
) -> Result<AzureOidcClient, AuthError> {
    let azure = app_state
        .get_oidc_provider_runtime(&"azure".to_string())
        .await
        .ok()
        .and_then(|runtime| runtime.azure_public_client)
        .ok_or(AuthError::SsoProviderNotConfigured {
            provider: Some("azure".to_string()),
        })?;
    build_azure_public_client(
        &app_state.sso_client,
        azure.client_id,
        redirect_uri.to_string(),
        azure.tenant_id,
    )
    .await
    .map_err(|e| {
        eprintln!("azure public oidc client build error: {e:?}");
        AuthError::ServiceTemporarilyUnavailable
    })
}

#[derive(Debug, thiserror::Error)]
enum IdTokenValidationError {
    #[error("OIDC claims validation failed: {0}")]
    Core(#[source] ClaimsVerificationError),
    #[error("Azure multitenant issuer validation failed: {0}")]
    Azure(#[source] anyhow::Error),
}

fn verify_id_token_claims<'a>(
    id_token: &'a CoreIdToken,
    oidc_client: &OidcClient,
    nonce: &Nonce,
    azure_multitenant_validation: Option<&AzureMultitenantValidation>,
) -> Result<(&'a CoreIdTokenClaims, Option<Uuid>), IdTokenValidationError> {
    let verifier = oidc_client.id_token_verifier();
    let claims = if azure_multitenant_validation.is_some() {
        id_token.claims(&verifier.require_issuer_match(false), nonce)
    } else {
        id_token.claims(&verifier, nonce)
    }
    .map_err(IdTokenValidationError::Core)?;
    let azure_tenant_id = azure_multitenant_validation
        .map(|validation| {
            validate_azure_multitenant_id_token(id_token, validation)
                .map_err(IdTokenValidationError::Azure)
        })
        .transpose()?;
    Ok((claims, azure_tenant_id))
}

/// Merge one provider identity into a user's identity map. Keyed by provider slug so a
/// runtime-configured provider needs no schema change; google/azure keep writing their
/// legacy columns too because dto/auth.rs still derives `sub` from them.
fn merged_identities(
    existing: &users::IdentityMap,
    provider: &str,
    subject: &str,
    email: Option<&str>,
    email_verified: bool,
    microsoft_ids: Option<&MicrosoftIds>,
) -> Option<serde_json::Value> {
    let provider = provider.to_ascii_lowercase();
    // A sign-in without usable IDs leaves the ones an earlier sign-in of this subject stored.
    let (tenant_id, object_id) = match microsoft_ids {
        Some(ids) => (Some(ids.tenant_id.clone()), Some(ids.object_id.clone())),
        None => existing
            .get(&provider)
            .filter(|previous| previous.subject == subject)
            .map(|previous| (previous.tenant_id.clone(), previous.object_id.clone()))
            .unwrap_or_default(),
    };
    let mut map = existing.clone();
    map.insert(
        provider,
        users::ProviderIdentity {
            subject: subject.to_string(),
            tenant_id,
            object_id,
            email: email.map(str::to_string),
            email_verified: Some(email_verified),
            linked_at: Some(Utc::now()),
        },
    );
    serde_json::to_value(map).ok()
}

const PLACEHOLDER_EMAIL_DOMAIN: &str = "users.noreply.oidc";
// The Grengin SSO proxy before website#82 invented this address for Azure logins without email.
const PROXY_PLACEHOLDER_EMAIL_DOMAIN: &str = "azure.noreply.oidc";

#[derive(Clone, Copy)]
struct AzureEmailEvidence {
    multitenant: bool,
    domain_owner_verified: Option<bool>,
}

fn id_token_email_verified(claim: Option<bool>, azure: Option<AzureEmailEvidence>) -> bool {
    match azure {
        // Any Entra tenant can set any user's `email` (nOAuth); only xms_edov or a single-tenant authority vouches for it.
        Some(evidence) if evidence.multitenant => evidence.domain_owner_verified.unwrap_or(false),
        Some(evidence) => evidence.domain_owner_verified.or(claim).unwrap_or(true),
        None => claim.unwrap_or(false),
    }
}

fn proxy_assertion_email_verified(claim: Option<bool>) -> bool {
    claim.unwrap_or(true)
}

fn proxy_assertion_email_link_verified(claim: Option<bool>) -> bool {
    claim == Some(true)
}

fn ensure_proxy_assertion_expected(use_grengin_proxy: bool) -> Result<(), AuthError> {
    if use_grengin_proxy {
        Ok(())
    } else {
        Err(AuthError::InvalidCallbackParameters)
    }
}

fn is_placeholder_email(email: &str) -> bool {
    email.rsplit_once('@').is_some_and(|(_, domain)| {
        [PLACEHOLDER_EMAIL_DOMAIN, PROXY_PLACEHOLDER_EMAIL_DOMAIN]
            .iter()
            .any(|placeholder| domain.eq_ignore_ascii_case(placeholder))
    })
}

pub(crate) fn ensure_email_domain_allowed(
    email: Option<&str>,
    email_verified: bool,
    allowed_domains: &[String],
) -> Result<(), AuthError> {
    let Some(email) = email else {
        return if allowed_domains.is_empty() {
            Ok(())
        } else {
            Err(AuthError::EmailDomainNotAllowed { domain: None })
        };
    };
    if !email_verified && !allowed_domains.is_empty() {
        return Err(AuthError::InvalidToken);
    }
    let Some((_, domain)) = email.split_once('@') else {
        return Err(AuthError::EmailDomainNotAllowed { domain: None });
    };
    if allowed_domains.is_empty() {
        return Ok(());
    }
    let domain = domain.to_ascii_lowercase();
    if allowed_domains
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&domain))
    {
        Ok(())
    } else {
        Err(AuthError::EmailDomainNotAllowed {
            domain: Some(domain),
        })
    }
}

fn email_link_allowed(
    mode: &EmailLinkingMode,
    email: &str,
    email_verified: bool,
    linked_subject: Option<&str>,
    subject: &str,
) -> bool {
    matches!(mode, EmailLinkingMode::VerifiedEmail)
        && email_verified
        && !is_placeholder_email(email)
        && linked_subject.is_none_or(|linked| linked == subject)
}

// An account an admin created that nobody has signed in to is an invitation for its email. The
// Grengin proxy vouches for that email, so its sign-in accepts the invitation even where linking
// an existing account by email is disabled (managed workspaces); a claimed account stays closed.
fn accepts_invitation(login: &SsoLogin<'_>, email: &str, user: &users::Model) -> bool {
    login.proxy_assertion
        && login.email_link_verified
        && !is_placeholder_email(email)
        && user.password.is_none()
        && user.google_id.is_none()
        && user.azure_id.is_none()
        && user.identity_map().is_empty()
}

fn ensure_pending_account_email(
    email: Option<&str>,
    email_verified: bool,
) -> Result<(), AuthError> {
    let Some(email) = email else {
        return Err(AuthError::InvalidToken);
    };
    let usable = email.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && !domain.is_empty() && !domain.contains('@')
    }) && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        && !is_placeholder_email(email);
    if email_verified && usable {
        Ok(())
    } else {
        Err(AuthError::InvalidToken)
    }
}

// Called only once tokens are granted. Accounts created before tourGuide
// existed have no stored value and are left alone, so they read as
// firstLogin: false. Returns None when nothing changed.
fn granted_login_metadata(user: &users::Model) -> Option<serde_json::Value> {
    merged_granted_login_metadata(user.tour_guide_metadata(), user.metadata.as_ref())
}

fn merged_granted_login_metadata(
    stored: Option<TourGuideMetadata>,
    existing_metadata: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    let mut tour_guide = stored?;
    if !tour_guide.record_granted_login() {
        return None;
    }
    tour_guide.merge_into(existing_metadata)
}

// Link checks and the identities merge read the row they then rewrite, so concurrent
// callbacks for the same user must serialise on it; otherwise one can link a different
// subject past the other's check or drop the other's identity.
async fn begin_login_transaction(
    db: &DatabaseConnection,
) -> Result<DatabaseTransaction, AuthError> {
    db.begin().await.map_err(|e| {
        eprintln!("db error while starting login transaction: {e:?}");
        AuthError::ServiceTemporarilyUnavailable
    })
}

fn locked_login_user_query(user_id: Uuid) -> Select<users::Entity> {
    users::Entity::find_by_id(user_id)
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .lock_exclusive()
}

async fn lock_user_for_login(
    txn: &DatabaseTransaction,
    user_id: Uuid,
) -> Result<users::Model, AuthError> {
    locked_login_user_query(user_id)
        .one(txn)
        .await
        .map_err(|e| {
            eprintln!("db error while locking user for login: {e:?}");
            AuthError::ServiceTemporarilyUnavailable
        })?
        .ok_or(AuthError::InvalidToken)
}

async fn commit_login_transaction(txn: DatabaseTransaction) -> Result<(), AuthError> {
    txn.commit().await.map_err(|e| {
        eprintln!("db error while committing login: {e:?}");
        AuthError::ServiceTemporarilyUnavailable
    })
}

fn oauth_session_key(provider: &str, state: &str) -> String {
    format!("{}:{state}", provider.trim().to_ascii_lowercase())
}

fn oauth_session_ttl() -> chrono::Duration {
    chrono::Duration::minutes(15)
}

pub async fn store_oauth_session(
    database: &DatabaseConnection,
    provider: &str,
    state: &str,
    pkce_verifier: String,
    nonce: String,
    redirect_uri: String,
) -> Result<(), AuthError> {
    // Abandoned sign-ins are never consumed, so expired rows are swept here.
    if let Err(error) = oauth_sessions::Entity::delete_many()
        .filter(oauth_sessions::Column::CreatedAt.lt(Utc::now() - oauth_session_ttl()))
        .exec(database)
        .await
    {
        eprintln!("db error while purging expired oauth sessions: {error:?}");
    }
    oauth_sessions::ActiveModel {
        state: Set(oauth_session_key(provider, state)),
        pkce_verifier: Set(pkce_verifier),
        nonce: Set(nonce),
        redirect_uri: Set(Some(redirect_uri)),
        created_at: Set(Utc::now()),
    }
    .insert(database)
    .await
    .map_err(|e| {
        eprintln!("db error while storing oauth session: {e:?}");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    Ok(())
}

async fn consume_oauth_session<C>(
    database: &C,
    provider: &str,
    state: &str,
) -> Result<Option<oauth_sessions::Model>, DbErr>
where
    C: ConnectionTrait,
{
    let mut sessions = oauth_sessions::Entity::delete_by_id(oauth_session_key(provider, state))
        .exec_with_returning(database)
        .await?;
    Ok(sessions.pop())
}

struct SsoLogin<'a> {
    provider: &'a str,
    subject: &'a str,
    email: Option<&'a str>,
    email_verified: bool,
    display_name: Option<&'a str>,
    picture: Option<&'a str>,
    hosted_domain: Option<&'a str>,
    email_linking: &'a EmailLinkingMode,
    jit_provisioning: bool,
    proxy_assertion: bool,
    // Claiming an account by email needs the proxy's explicit `true`; older proxies omit the claim.
    email_link_verified: bool,
    // Microsoft only, from the verified proxy assertion or the validated ID token.
    microsoft_ids: Option<&'a MicrosoftIds>,
    managed_starter: &'a GatewayStarter,
}

impl SsoLogin<'_> {
    fn normalized_provider(&self) -> String {
        self.provider.trim().to_ascii_lowercase()
    }

    fn legacy_subject(&self, legacy_provider: &str) -> Option<String> {
        (self.normalized_provider() == legacy_provider).then(|| self.subject.to_string())
    }

    fn identities_with(&self, existing: &users::IdentityMap) -> Option<serde_json::Value> {
        merged_identities(
            existing,
            self.provider,
            self.subject,
            self.email,
            self.email_verified,
            self.microsoft_ids,
        )
    }
}

fn ensure_login_status(status: &UserStatus) -> Result<(), AuthError> {
    match status {
        UserStatus::Deactivated | UserStatus::Suspended | UserStatus::Deleted => {
            Err(AuthError::AccountDeactivated)
        }
        UserStatus::Pending => Err(AuthError::AccountPendingApproval),
        _ => Ok(()),
    }
}

fn holds_identity(login: &SsoLogin<'_>) -> SimpleExpr {
    let identity = serde_json::json!({ login.normalized_provider(): { "subject": login.subject } });
    Expr::cust_with_values(r#""identities" @> $1::jsonb"#, [identity])
}

async fn find_user_by_identity(
    txn: &DatabaseTransaction,
    login: &SsoLogin<'_>,
) -> Result<Option<Uuid>, AuthError> {
    let provider = login.normalized_provider();
    // Oldest first: a duplicate row for one identity can only come from a lost first-login race,
    // and the oldest is the one that was provisioned (and, on a fresh instance, made Super Admin).
    let user = users::Entity::find()
        .filter(holds_identity(login))
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .order_by_asc(users::Column::CreatedAt)
        .one(txn)
        .await
        .map_err(|e| {
            eprintln!("db error while fetching user: {e:?}");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    if user.is_some() {
        return Ok(user.map(|user| user.id));
    }
    let legacy_column = match provider.as_str() {
        "google" => users::Column::GoogleId,
        "azure" => users::Column::AzureId,
        _ => return Ok(None),
    };
    users::Entity::find()
        .filter(legacy_column.eq(login.subject))
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .order_by_asc(users::Column::CreatedAt)
        .one(txn)
        .await
        .map(|user| user.map(|user| user.id))
        .map_err(|error| {
            eprintln!("db error while fetching legacy OIDC identity: {error:?}");
            AuthError::ServiceTemporarilyUnavailable
        })
}

// owner_bootstrap stores the configured owner email lowercased while IdPs return any casing.
async fn find_user_by_email(
    txn: &DatabaseTransaction,
    email: &str,
) -> Result<Option<Uuid>, AuthError> {
    users::Entity::find()
        .filter(
            Expr::expr(Func::lower(Expr::col(users::Column::Email)))
                .eq(Func::lower(Expr::val(email))),
        )
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .order_by_asc(users::Column::CreatedAt)
        .one(txn)
        .await
        .map(|user| user.map(|user| user.id))
        .map_err(|e| {
            eprintln!("db error while fetching user by email: {e:?}");
            AuthError::ServiceTemporarilyUnavailable
        })
}

// The person only sees an invalid token, so the log says why, without the person or their tenant.
fn microsoft_sign_in_refused(reason: &str) -> AuthError {
    eprintln!("Microsoft sign-in refused: {reason}");
    AuthError::InvalidToken
}

async fn find_user_by_microsoft_ids(
    txn: &DatabaseTransaction,
    ids: &MicrosoftIds,
) -> Result<Option<Uuid>, AuthError> {
    let users = users::Entity::find()
        .select_only()
        .column(users::Column::Id)
        .filter(Expr::cust_with_values(
            r#""identities" @> $1::jsonb"#,
            [ids.identities_match()],
        ))
        .filter(users::Column::Status.ne(UserStatus::Deleted))
        .limit(2)
        .into_tuple::<Uuid>()
        .all(txn)
        .await
        .map_err(|_| {
            eprintln!("db error while fetching user by Microsoft IDs");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    match users.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(*id)),
        _ => Err(microsoft_sign_in_refused("several accounts hold these IDs")),
    }
}

// The legacy columns are unique and a deleted account keeps its subject there. A live account
// signing in with a subject a deleted one still holds keeps it in `identities` only, which sign-in
// reads first. Checked up front because the unique violation's message would log the subject.
async fn unless_held_elsewhere(
    txn: &DatabaseTransaction,
    column: users::Column,
    subject: String,
    user_id: Uuid,
) -> Result<Option<String>, AuthError> {
    let held = users::Entity::find()
        .filter(column.eq(subject.as_str()))
        .filter(users::Column::Id.ne(user_id))
        .count(txn)
        .await
        .map_err(|_| {
            eprintln!("db error while checking a legacy subject column");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    Ok((held == 0).then_some(subject))
}

// Microsoft issues every app its own subject for a person, so moving the provider between
// Grengin's SSO proxy and the organization's own app changes everyone's subject. Their tenant and
// object IDs stay the same, so an account with both re-links to the new subject.
async fn claim_by_microsoft_ids(
    txn: &DatabaseTransaction,
    login: &SsoLogin<'_>,
) -> Result<Option<users::Model>, AuthError> {
    let Some(ids) = login.microsoft_ids else {
        return Ok(None);
    };
    let Some(user_id) = find_user_by_microsoft_ids(txn, ids).await? else {
        return Ok(None);
    };
    let user = lock_user_for_login(txn, user_id).await?;
    // The account may have been re-linked between the lookup and the lock.
    let stored = user
        .identity_for("azure")
        .and_then(|identity| identity.microsoft_ids());
    if stored.as_ref() != Some(ids) {
        return Err(microsoft_sign_in_refused(
            "the account was re-linked during the sign-in",
        ));
    }
    if user
        .identity_for("azure")
        .is_some_and(|identity| identity.subject != login.subject)
        && find_user_by_identity(txn, login)
            .await?
            .is_some_and(|subject_user_id| subject_user_id != user_id)
    {
        return Err(microsoft_sign_in_refused(
            "the subject and the IDs belong to different accounts",
        ));
    }
    ensure_login_status(&user.status)?;
    let now = Utc::now();
    let mut active_user: users::ActiveModel = user.clone().into();
    if user.azure_id.as_deref() != Some(login.subject) {
        active_user.azure_id = Set(unless_held_elsewhere(
            txn,
            users::Column::AzureId,
            login.subject.to_string(),
            user.id,
        )
        .await?);
    }
    active_user.identities = Set(login.identities_with(&user.identity_map()));
    active_user.updated_at = Set(now);
    active_user.last_login_at = Set(now);
    active_user.update(txn).await.map_err(|_| {
        eprintln!("db error while re-linking a Microsoft account");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    Ok(Some(user))
}

async fn claim_existing_user(
    txn: &DatabaseTransaction,
    login: &SsoLogin<'_>,
) -> Result<Option<users::Model>, AuthError> {
    if let Some(user) = claim_by_microsoft_ids(txn, login).await? {
        return Ok(Some(user));
    }
    if let Some(user_id) = find_user_by_identity(txn, login).await? {
        let user = lock_user_for_login(txn, user_id).await?;
        if let Some(incoming) = login.microsoft_ids
            && user
                .identity_for("azure")
                .and_then(|identity| identity.microsoft_ids())
                .is_some_and(|stored| &stored != incoming)
        {
            return Err(microsoft_sign_in_refused(
                "the account is linked to other IDs",
            ));
        }
        ensure_login_status(&user.status)?;
        let mut active_user: users::ActiveModel = user.clone().into();
        active_user.identities = Set(login.identities_with(&user.identity_map()));
        active_user.last_login_at = Set(Utc::now());
        active_user.update(txn).await.map_err(|e| {
            eprintln!("db error while updating user {:?}", e);
            AuthError::ServiceTemporarilyUnavailable
        })?;
        return Ok(Some(user));
    }
    let Some(email) = login.email else {
        return Ok(None);
    };
    let Some(user_id) = find_user_by_email(txn, email).await? else {
        return Ok(None);
    };
    let user = lock_user_for_login(txn, user_id).await?;
    // An admin may have changed the address between the lookup and the lock; the account it was
    // found by is no longer this email's.
    if user.email.to_lowercase() != email.to_lowercase() {
        return Ok(None);
    }
    let provider = login.normalized_provider();
    // A login that may not claim this account learns nothing about it, not even its status.
    let linked_identity = user.identity_for(&provider);
    if !email_link_allowed(
        login.email_linking,
        email,
        login.email_link_verified,
        linked_identity
            .as_ref()
            .map(|identity| identity.subject.as_str()),
        login.subject,
    ) && !accepts_invitation(login, email, &user)
    {
        return Err(AuthError::InvalidToken);
    }
    ensure_login_status(&user.status)?;
    let mut active_user: users::ActiveModel = user.clone().into();
    if user.google_id.is_none()
        && let Some(google_id) = login.legacy_subject("google")
    {
        active_user.google_id =
            Set(unless_held_elsewhere(txn, users::Column::GoogleId, google_id, user.id).await?);
    }
    if user.azure_id.is_none()
        && let Some(azure_id) = login.legacy_subject("azure")
    {
        active_user.azure_id =
            Set(unless_held_elsewhere(txn, users::Column::AzureId, azure_id, user.id).await?);
    }
    active_user.identities = Set(login.identities_with(&user.identity_map()));
    active_user.updated_at = Set(Utc::now());
    active_user.last_login_at = Set(Utc::now());
    active_user.update(txn).await.map_err(|e| {
        eprintln!("db error while updating user {:?}", e);
        AuthError::ServiceTemporarilyUnavailable
    })?;
    Ok(Some(user))
}

// A deleted account keeps its identities, legacy subject (unique) and email, so provisioning would either
// conflict or quietly give a removed person a fresh account.
async fn ensure_not_deleted_account(
    txn: &DatabaseTransaction,
    login: &SsoLogin<'_>,
    email: &str,
) -> Result<(), AuthError> {
    let mut holder = Condition::any()
        .add(
            Expr::expr(Func::lower(Expr::col(users::Column::Email)))
                .eq(Func::lower(Expr::val(email))),
        )
        .add(holds_identity(login));
    if let Some(subject) = login.legacy_subject("google") {
        holder = holder.add(users::Column::GoogleId.eq(subject));
    }
    if let Some(subject) = login.legacy_subject("azure") {
        holder = holder.add(users::Column::AzureId.eq(subject));
    }
    // A new app means a new subject, so a deleted account is also recognised by its Microsoft IDs.
    if let Some(ids) = login.microsoft_ids {
        holder = holder.add(Expr::cust_with_values(
            r#""identities" @> $1::jsonb"#,
            [ids.identities_match()],
        ));
    }
    let deleted = users::Entity::find()
        .filter(users::Column::Status.eq(UserStatus::Deleted))
        .filter(holder)
        .count(txn)
        .await
        .map_err(|e| {
            eprintln!("db error while checking deleted accounts {e:?}");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    if deleted > 0 {
        return Err(AuthError::AccountDeactivated);
    }
    Ok(())
}

// Caller must hold lock_first_user_bootstrap so the first-user decision and insert are atomic.
async fn provision_sso_user(
    txn: &DatabaseTransaction,
    login: &SsoLogin<'_>,
    attachment: impl FnOnce() -> Result<bool, llm_plugin::ProviderError>,
) -> Result<users::Model, AuthError> {
    let is_first_user = users::Entity::find().count(txn).await.map_err(|e| {
        eprintln!("db error while counting users {:?}", e);
        AuthError::ServiceTemporarilyUnavailable
    })? == 0;
    if !is_first_user && !login.jit_provisioning {
        return Err(AuthError::SsoJitProvisioningDisabled {
            provider: Some(login.provider.to_string()),
        });
    }
    let initial_status = if is_first_user {
        UserStatus::Active
    } else {
        ensure_pending_account_email(login.email, login.email_verified)?;
        UserStatus::Pending
    };
    let role_name = if is_first_user {
        ROLE_SUPER_ADMIN
    } else {
        ROLE_USER
    };
    let role = roles::Entity::find()
        .filter(roles::Column::Name.eq(role_name))
        .one(txn)
        .await
        .map_err(|e| {
            eprintln!("role lookup error: {e}");
            AuthError::ServiceTemporarilyUnavailable
        })?
        .ok_or_else(|| {
            eprintln!("the {role_name} role is missing; run migrations before SSO sign-in");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    let email = login
        .email
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}@{PLACEHOLDER_EMAIL_DOMAIN}", login.subject));
    ensure_not_deleted_account(txn, login, &email).await?;
    let now = Utc::now();
    let new_user = users::ActiveModel {
        id: Set(Uuid::new_v4()),
        email: Set(email),
        name: Set(login.display_name.map(str::to_string)),
        google_id: Set(login.legacy_subject("google")),
        azure_id: Set(login.legacy_subject("azure")),
        email_verified: Set(login.email_verified),
        created_at: Set(now),
        updated_at: Set(now),
        last_login_at: Set(now),
        password_changed_at: Set(None),
        department_id: Set(None),
        is_independent: Set(false),
        effective_permissions: Set(None),
        status: Set(initial_status),
        mfa_enabled: Set(false),
        mfa_secret: Set(None),
        picture: Set(login.picture.map(str::to_string)),
        password: Set(None),
        metadata: Set(TourGuideMetadata::default().merge_into(None)),
        hd: Set(login.hosted_domain.map(str::to_string)),
        identities: Set(login.identities_with(&users::IdentityMap::new())),
    };
    let inserted_user = new_user.insert(txn).await.map_err(|e| {
        eprintln!("db error while inserting user {e:?}");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    user_role_assignments::ActiveModel {
        id: Set(Uuid::new_v4()),
        user_id: Set(inserted_user.id),
        role_id: Set(role.id),
        scope_department_id: Set(None),
        assigned_by: Set(inserted_user.id),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(txn)
    .await
    .map_err(|e| {
        eprintln!("db error while assigning the new user's role {e:?}");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    if is_first_user
        && login.proxy_assertion
        && attachment().map_err(|_| AuthError::ServiceTemporarilyUnavailable)?
    {
        super::grengin_consent::preinstall_for_managed_creator(txn, login.managed_starter).await?;
    }
    Ok(inserted_user)
}

// Shared by every sign-in protocol (OIDC, OAuth2 adapter, proxy assertion) once the identity is verified.
async fn resolve_sso_user(
    database: &DatabaseConnection,
    login: &SsoLogin<'_>,
) -> Result<users::Model, AuthError> {
    resolve_sso_user_with_attachment(
        database,
        login,
        super::grengin_grant::GrenginGrant::has_managed_attachment,
    )
    .await
}

async fn resolve_sso_user_with_attachment(
    database: &DatabaseConnection,
    login: &SsoLogin<'_>,
    attachment: impl FnOnce() -> Result<bool, llm_plugin::ProviderError>,
) -> Result<users::Model, AuthError> {
    let txn = begin_login_transaction(database).await?;
    if let Some(user) = claim_existing_user(&txn, login).await? {
        commit_login_transaction(txn).await?;
        return Ok(user);
    }
    lock_first_user_bootstrap(&txn).await.map_err(|e| {
        eprintln!("db error while locking first-user bootstrap {e:?}");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    // Concurrent first logins of one identity all miss above; whoever waited on the lock must
    // see the row the winner committed instead of inserting a duplicate.
    if let Some(user) = claim_existing_user(&txn, login).await? {
        commit_login_transaction(txn).await?;
        return Ok(user);
    }
    let user = provision_sso_user(&txn, login, attachment).await?;
    commit_login_transaction(txn).await?;
    let _ = AuthorizationService::new(database)
        .recompute_effective_permissions(user.id)
        .await;
    if user.status == UserStatus::Pending {
        return Err(AuthError::AccountPendingApproval);
    }
    Ok(user)
}

pub async fn oidc_oauth_callback(
    provider: AuthProvider,
    cb: AuthCallback,
    app_state: SharedState,
    exchange_mode: CallbackExchangeMode,
) -> Result<(StatusCode, Json<AuthToken>), AuthError> {
    let apple_display_name = provider
        .eq_ignore_ascii_case("apple")
        .then(|| apple_callback_display_name(cb.user.as_deref()))
        .flatten();
    if let Some(error) = cb.error {
        eprintln!("OAuth error: {} - {:?}", error, cb.error_description);
        return Err(AuthError::InvalidCallbackParameters);
    }
    if matches!(exchange_mode, CallbackExchangeMode::AzureMobilePublic)
        && !provider.eq_ignore_ascii_case("azure")
    {
        return Err(AuthError::InvalidProvider {
            provider: Some(provider.clone()),
        });
    }
    let runtime = app_state
        .get_oidc_provider_runtime(&provider)
        .await
        .map_err(|_| AuthError::InvalidProvider {
            provider: Some(provider.clone()),
        })?;
    if !runtime.is_enabled {
        return Err(AuthError::SsoProviderDisabledByAdmin {
            provider: Some(provider.clone()),
        });
    }
    let default_redirect_uri = Some(runtime.redirect_url.clone());
    let sess = consume_oauth_session(&app_state.database, &provider, &cb.state)
        .await
        .map_err(|e| {
            eprintln!("db error while consuming oauth session: {e:?}");
            AuthError::ServiceTemporarilyUnavailable
        })?
        .ok_or(AuthError::InvalidToken)?;
    // Reject sessions older than 15 minutes — prevents indefinitely-valid state tokens.
    if sess.created_at < Utc::now() - oauth_session_ttl() {
        return Err(AuthError::InvalidToken);
    }
    let redirect_uri_value = sess
        .redirect_uri
        .clone()
        .unwrap_or(
            default_redirect_uri.ok_or(AuthError::SsoProviderNotConfigured {
                provider: Some(provider.clone()),
            })?,
        );
    let is_mobile_redirect = is_azure_mobile_redirect_uri(&provider, &redirect_uri_value);
    if matches!(exchange_mode, CallbackExchangeMode::AzureMobilePublic) && !is_mobile_redirect {
        return Err(AuthError::InvalidRedirectUri {
            redirect_uri: Some(redirect_uri_value),
        });
    }
    let redirect_uri = RedirectUrl::new(redirect_uri_value.clone()).map_err(|_| {
        AuthError::InvalidRedirectUri {
            redirect_uri: sess.redirect_uri.clone(),
        }
    })?;
    let mut proxy_email_verified_claim = None;
    // Read only from the verified proxy assertion or the validated ID token, never the request
    // or UserInfo.
    let mut microsoft_ids = None;
    let identity = if let Some(assertion) = cb.assertion.clone() {
        ensure_proxy_assertion_expected(runtime.use_grengin_proxy)?;
        let expected_audience =
            origin_from_url(&redirect_uri_value).ok_or(AuthError::InvalidRedirectUri {
                redirect_uri: Some(redirect_uri_value.clone()),
            })?;
        let claims = verify_proxy_assertion(
            &app_state,
            &provider,
            &assertion,
            &sess.nonce,
            &expected_audience,
        )
        .await?;
        proxy_email_verified_claim = Some(claims.email_verified);
        microsoft_ids = claims.microsoft_ids();
        VerifiedIdentity {
            subject: claims.provider_sub.ok_or(AuthError::InvalidToken)?,
            email: claims.email,
            email_verified: proxy_assertion_email_verified(claims.email_verified),
            display_name: claims.name,
            picture: claims.picture,
            hosted_domain: None,
        }
    } else {
        let code = cb.code.ok_or(AuthError::InvalidCallbackParameters)?;
        if let Some(AuthProtocolClient::OAuth2(adapter)) = runtime.client.clone() {
            adapter
                .complete(code, sess.pkce_verifier.clone(), &app_state.sso_client)
                .await
                .map_err(|error| {
                    eprintln!("OAuth2 sign-in completion failed: {error}");
                    match error {
                        OAuth2AdapterError::MissingVerifiedEmail
                        | OAuth2AdapterError::InvalidIdentity => AuthError::InvalidToken,
                        _ => AuthError::ServiceTemporarilyUnavailable,
                    }
                })?
        } else {
            let use_public_azure_client = is_mobile_redirect;
            let (mut oidc_client, mut azure_multitenant_validation) = if use_public_azure_client {
                let azure =
                    build_azure_public_client_for_redirect(&app_state, &redirect_uri_value).await?;
                (azure.client, azure.multitenant_validation)
            } else {
                match (
                    runtime.client.clone(),
                    runtime.azure_multitenant_validation.clone(),
                ) {
                    (Some(AuthProtocolClient::Oidc(client)), validation) => (client, validation),
                    _ => {
                        return Err(AuthError::SsoProviderNotConfigured {
                            provider: Some(provider.clone()),
                        });
                    }
                }
            };
            let mut token_request = oidc_client
                .exchange_code(AuthorizationCode::new(code))
                .map_err(|error| {
                    eprintln!("OIDC token request construction failed: {error:?}");
                    AuthError::ServiceTemporarilyUnavailable
                })?
                .set_redirect_uri(Cow::Owned(redirect_uri));
            if runtime.configuration.uses_pkce() {
                token_request = token_request
                    .set_pkce_verifier(PkceCodeVerifier::new(sess.pkce_verifier.clone()));
            }
            let token_resp = token_request
                .request_async(&app_state.sso_client)
                .await
                .map_err(|e| {
                    eprintln!("token exchange err: {e:?}");
                    AuthError::ServiceTemporarilyUnavailable
                })?;
            let nonce = Nonce::new(sess.nonce.clone());
            let id_token = token_resp
                .id_token()
                .ok_or(AuthError::ServiceTemporarilyUnavailable)?;
            let (claims, _verified_azure_tenant_id) = match verify_id_token_claims(
                id_token,
                &oidc_client,
                &nonce,
                azure_multitenant_validation.as_ref(),
            ) {
                Ok(c) => c,
                Err(e) => {
                    let should_refresh = matches!(
                        e,
                        IdTokenValidationError::Core(
                            ClaimsVerificationError::SignatureVerification(_)
                        )
                    );
                    if !should_refresh {
                        eprintln!("id_token claims verification failed (non-refreshable): {e}");
                        return Err(AuthError::InvalidToken);
                    }
                    if let Some(validation) = azure_multitenant_validation.as_ref() {
                        invalidate_azure_multitenant_cache(validation.authority()).await;
                    }
                    if use_public_azure_client {
                        let azure =
                            build_azure_public_client_for_redirect(&app_state, &redirect_uri_value)
                                .await?;
                        oidc_client = azure.client;
                        azure_multitenant_validation = azure.multitenant_validation;
                    } else {
                        app_state
                            .refresh_oidc_client(&provider)
                            .await
                            .map_err(|err| {
                                eprintln!("oidc client refresh error: {err:?}");
                                AuthError::ServiceTemporarilyUnavailable
                            })?;

                        let refreshed_runtime = app_state
                            .get_oidc_provider_runtime(&provider)
                            .await
                            .map_err(|_| AuthError::SsoProviderNotConfigured {
                                provider: Some(provider.clone()),
                            })?;
                        oidc_client = match refreshed_runtime.client {
                            Some(AuthProtocolClient::Oidc(client)) => client,
                            _ => {
                                return Err(AuthError::SsoProviderNotConfigured {
                                    provider: Some(provider.clone()),
                                });
                            }
                        };
                        azure_multitenant_validation =
                            refreshed_runtime.azure_multitenant_validation;
                    }

                    verify_id_token_claims(
                        id_token,
                        &oidc_client,
                        &nonce,
                        azure_multitenant_validation.as_ref(),
                    )
                    .map_err(|e2| {
                        eprintln!("id_token claims verification failed after refresh: {e2}");
                        AuthError::InvalidToken
                    })?
                }
            };
            // Keep the persisted subject unchanged for compatibility with existing Entra users.
            let subject = claims.subject().as_str().to_string();
            let mut email = claims.email().map(|e| e.as_str().to_string());
            let azure_email_evidence =
                provider
                    .eq_ignore_ascii_case("azure")
                    .then(|| AzureEmailEvidence {
                        multitenant: azure_multitenant_validation.is_some(),
                        domain_owner_verified: azure_email_domain_owner_verified(id_token),
                    });
            let mut email_verified =
                id_token_email_verified(claims.email_verified(), azure_email_evidence);
            let picture = claims
                .picture()
                .and_then(|pic_claim| pic_claim.get(None))
                .map(|url| url.as_str().to_owned());
            let hosted_domain = claims
                .website()
                .and_then(|website_claim| website_claim.get(None))
                .map(|url| url.as_str().to_owned());
            if azure_email_evidence.is_some() {
                microsoft_ids = azure_id_token_user_ids(id_token);
            }
            let mut display_name = claims
                .name()
                .and_then(|n| n.get(None).map(|s| s.to_string()))
                .or(apple_display_name);
            if email.is_none() {
                if let Ok(request) = oidc_client.user_info(
                    token_resp.access_token().to_owned(),
                    Some(claims.subject().clone()),
                ) {
                    let info: CoreUserInfoClaims = request
                        .request_async(&app_state.sso_client)
                        .await
                        .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?;
                    email = info.email().map(|e| e.as_str().to_string());
                    email_verified = id_token_email_verified(
                        info.email_verified().or(claims.email_verified()),
                        azure_email_evidence,
                    );
                    if display_name.is_none() {
                        display_name = info.name().and_then(|n| n.get(None).map(|s| s.to_string()));
                    }
                }
            }
            VerifiedIdentity {
                subject,
                email,
                email_verified,
                display_name,
                picture,
                hosted_domain,
            }
        }
    };
    let VerifiedIdentity {
        subject: sub,
        email,
        email_verified,
        display_name,
        picture,
        hosted_domain: hd,
    } = identity;

    ensure_email_domain_allowed(email.as_deref(), email_verified, &runtime.allowed_domains)?;
    let managed_starter =
        super::grengin_consent::managed_creator_starter(&app_state, cb.assertion.is_some()).await;
    let login = SsoLogin {
        provider: &provider,
        subject: &sub,
        email: email.as_deref(),
        email_verified,
        display_name: display_name.as_deref(),
        picture: picture.as_deref(),
        hosted_domain: hd.as_deref(),
        email_linking: &runtime.configuration.email_linking,
        jit_provisioning: app_state.sso_jit_provisioning_enabled(&provider).await,
        proxy_assertion: cb.assertion.is_some(),
        email_link_verified: proxy_email_verified_claim
            .map_or(email_verified, proxy_assertion_email_link_verified),
        microsoft_ids: microsoft_ids.as_ref(),
        managed_starter: &managed_starter,
    };
    let user = resolve_sso_user(&app_state.database, &login).await?;

    let access_token_claims =
        Claims::new_access_token(user.email.clone(), user.name.clone(), user.id);
    let refresh_token_claims = RefreshClaims::new_refresh_token(user.email.clone(), user.id);
    let authz = AuthorizationService::new(&app_state.database);
    let mut roles_map = authz.user_roles_map(&[user.id]).await?;
    let roles = roles_map.remove(&user.id).unwrap_or_default();
    if let Some(metadata) = granted_login_metadata(&user) {
        let mut active_user: users::ActiveModel = user.clone().into();
        active_user.metadata = Set(Some(metadata));
        active_user.update(&app_state.database).await.map_err(|e| {
            eprintln!("db error while recording login {:?}", e);
            AuthError::ServiceTemporarilyUnavailable
        })?;
    }
    let is_super_admin = roles.iter().any(|r| r == "Super Admin");
    let user_response = User {
        id: user.id,
        sub: sub.clone(),
        email: user.email,
        name: user.name,
        picture,
        hd: user.hd,
        roles,
        status: user.status,
        department_id: user.department_id,
        is_super_admin,
        has_password: user.password.is_some(),
        mfa_enabled: user.mfa_enabled,
        last_login_at: Some(user.last_login_at),
        password_changed_at: None,
        created_at: user.created_at,
        updated_at: user.updated_at,
        effective_permissions: user.effective_permissions,
    };

    let resp = AuthToken {
        access_token: access_token_claims.get_token_string(),
        token_type: TokenType::Bearer,
        expires_in: ACCESS_TOKEN_TTL_SECS as i32,
        refresh_token: Some(refresh_token_claims.get_token_string()),
        user: Some(user_response),
    };
    Ok((StatusCode::OK, Json(resp)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_database::FreshDatabase;
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    use openidconnect::{
        AuthUrl, ClientId, ClientSecret, EmptyAdditionalProviderMetadata, IssuerUrl,
        JsonWebKeySetUrl, ResponseTypes, TokenUrl, UserInfoUrl,
        core::{
            CoreClient, CoreJsonWebKeySet, CoreJwsSigningAlgorithm, CoreProviderMetadata,
            CoreResponseType, CoreSubjectIdentifierType,
        },
    };
    use std::{collections::HashMap, str::FromStr};

    const TEST_CLIENT_ID: &str = "azure-test-client";
    const TEST_CLIENT_SECRET: &[u8] = b"azure-test-client-secret";
    const TEST_KEY_ID: &str = "azure-test-key";
    const TEST_TENANT_ID: &str = "ff507be6-32aa-4573-99a0-185d88089a7e";

    fn multitenant_test_client() -> OidcClient {
        let metadata = CoreProviderMetadata::new(
            IssuerUrl::new("https://login.microsoftonline.com/{tenantid}/v2.0".to_string())
                .expect("issuer URL"),
            AuthUrl::new("https://login.microsoftonline.com/common/oauth2/v2.0/authorize".into())
                .expect("authorization URL"),
            JsonWebKeySetUrl::new(
                "https://login.microsoftonline.com/common/discovery/v2.0/keys".into(),
            )
            .expect("JWKS URL"),
            vec![ResponseTypes::new(vec![CoreResponseType::Code])],
            vec![CoreSubjectIdentifierType::Public],
            vec![CoreJwsSigningAlgorithm::HmacSha256],
            EmptyAdditionalProviderMetadata {},
        )
        .set_token_endpoint(Some(
            TokenUrl::new("https://login.microsoftonline.com/common/oauth2/v2.0/token".into())
                .expect("token URL"),
        ))
        .set_userinfo_endpoint(Some(
            UserInfoUrl::new("https://graph.microsoft.com/oidc/userinfo".into())
                .expect("userinfo URL"),
        ))
        .set_jwks(CoreJsonWebKeySet::new(Vec::new()));
        CoreClient::from_provider_metadata(
            metadata,
            ClientId::new(TEST_CLIENT_ID.to_string()),
            Some(ClientSecret::new(
                String::from_utf8(TEST_CLIENT_SECRET.to_vec()).expect("client secret"),
            )),
        )
    }

    fn multitenant_validation() -> AzureMultitenantValidation {
        AzureMultitenantValidation::new(
            "common",
            HashMap::from([(
                TEST_KEY_ID.to_string(),
                "https://login.microsoftonline.com/{tenantid}/v2.0".to_string(),
            )]),
        )
    }

    fn signed_azure_token(
        tenant_id: &str,
        issuer: &str,
        audience: &str,
        nonce: &str,
    ) -> CoreIdToken {
        let now = Utc::now().timestamp();
        let claims = serde_json::json!({
            "iss": issuer,
            "sub": "azure-subject",
            "aud": audience,
            "exp": now + 300,
            "iat": now,
            "nonce": nonce,
            "tid": tenant_id
        });
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some(TEST_KEY_ID.to_string());
        let token = jsonwebtoken::encode(
            &header,
            &claims,
            &EncodingKey::from_secret(TEST_CLIENT_SECRET),
        )
        .expect("signed test token");
        CoreIdToken::from_str(&token).expect("OIDC ID token")
    }

    #[test]
    fn multitenant_verifier_preserves_existing_subject_representation() {
        let client = multitenant_test_client();
        let validation = multitenant_validation();
        let nonce = Nonce::new("expected-nonce".to_string());
        let issuer = format!("https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0");
        let token = signed_azure_token(TEST_TENANT_ID, &issuer, TEST_CLIENT_ID, nonce.secret());

        let (claims, tenant_id) =
            verify_id_token_claims(&token, &client, &nonce, Some(&validation))
                .expect("valid Azure multitenant token");

        assert_eq!(claims.subject().as_str(), "azure-subject");
        assert_eq!(tenant_id.expect("tenant ID").to_string(), TEST_TENANT_ID);
    }

    #[test]
    fn multitenant_verifier_rejects_wrong_issuer_audience_and_nonce() {
        let client = multitenant_test_client();
        let validation = multitenant_validation();
        let nonce = Nonce::new("expected-nonce".to_string());
        let issuer = format!("https://login.microsoftonline.com/{TEST_TENANT_ID}/v2.0");
        let wrong_issuer = signed_azure_token(
            TEST_TENANT_ID,
            "https://login.microsoftonline.com/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee/v2.0",
            TEST_CLIENT_ID,
            nonce.secret(),
        );
        let wrong_audience =
            signed_azure_token(TEST_TENANT_ID, &issuer, "other-client", nonce.secret());
        let wrong_nonce =
            signed_azure_token(TEST_TENANT_ID, &issuer, TEST_CLIENT_ID, "other-nonce");

        assert!(matches!(
            verify_id_token_claims(&wrong_issuer, &client, &nonce, Some(&validation)),
            Err(IdTokenValidationError::Azure(_))
        ));
        assert!(matches!(
            verify_id_token_claims(&wrong_audience, &client, &nonce, Some(&validation)),
            Err(IdTokenValidationError::Core(
                ClaimsVerificationError::InvalidAudience(_)
            ))
        ));
        assert!(matches!(
            verify_id_token_claims(&wrong_nonce, &client, &nonce, Some(&validation)),
            Err(IdTokenValidationError::Core(
                ClaimsVerificationError::InvalidNonce(_)
            ))
        ));
    }

    #[test]
    fn granted_login_sets_first_login_on_the_first_granted_token() {
        let existing = serde_json::json!({"otherFeature": {"flag": true}});
        let value =
            merged_granted_login_metadata(Some(TourGuideMetadata::default()), Some(&existing))
                .expect("first granted login is written");

        assert_eq!(value["otherFeature"]["flag"], true);
        assert_eq!(value["tourGuide"]["firstLogin"], true);
        assert!(value["tourGuide"]["firstLoginAt"].is_string());
    }

    #[test]
    fn granted_login_clears_first_login_on_the_next_granted_token() {
        let first_login_at = Utc::now();
        let after_first_login = TourGuideMetadata {
            first_login: true,
            first_login_at: Some(first_login_at),
            guide_page_count: 3,
        };

        let value = merged_granted_login_metadata(Some(after_first_login), None)
            .expect("second granted login is written");
        let tour_guide: TourGuideMetadata =
            serde_json::from_value(value["tourGuide"].clone()).unwrap();

        assert!(!tour_guide.first_login);
        assert_eq!(tour_guide.first_login_at, Some(first_login_at));
        assert_eq!(tour_guide.guide_page_count, 3);
    }

    #[test]
    fn granted_login_skips_the_write_after_first_login_is_cleared() {
        let after_second_login = TourGuideMetadata {
            first_login: false,
            first_login_at: Some(Utc::now()),
            guide_page_count: 7,
        };

        assert_eq!(
            merged_granted_login_metadata(Some(after_second_login), None),
            None
        );
    }

    #[test]
    fn granted_login_leaves_accounts_from_before_tour_guide_alone() {
        let existing = serde_json::json!({"otherFeature": {"flag": true}});

        assert_eq!(merged_granted_login_metadata(None, Some(&existing)), None);
    }

    #[test]
    fn login_updates_lock_the_live_user_row() {
        use sea_orm::{DbBackend, QueryTrait};

        let sql = locked_login_user_query(Uuid::nil())
            .build(DbBackend::Postgres)
            .to_string();

        assert!(sql.ends_with("FOR UPDATE"), "{sql}");
        assert!(sql.contains(r#""users"."status" <> 'deleted'"#), "{sql}");
    }

    #[test]
    fn identity_merge_replaces_only_the_same_provider() {
        let first = merged_identities(
            &users::IdentityMap::new(),
            "okta",
            "old-subject",
            None,
            true,
            None,
        )
        .expect("first identity map");
        let first: users::IdentityMap =
            serde_json::from_value(first).expect("parsed first identity map");
        let second = merged_identities(&first, "OKTA", "new-subject", None, true, None)
            .expect("second identity map");
        let second: users::IdentityMap =
            serde_json::from_value(second).expect("parsed second identity map");

        assert_eq!(second.len(), 1);
        assert_eq!(second["okta"].subject, "new-subject");
    }

    fn domains(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    const SINGLE_TENANT_AZURE: AzureEmailEvidence = AzureEmailEvidence {
        multitenant: false,
        domain_owner_verified: None,
    };
    const MULTITENANT_AZURE: AzureEmailEvidence = AzureEmailEvidence {
        multitenant: true,
        domain_owner_verified: None,
    };

    #[test]
    fn id_token_email_verified_claim_is_honoured() {
        assert!(id_token_email_verified(Some(true), None));
        assert!(!id_token_email_verified(Some(false), None));
    }

    #[test]
    fn missing_email_verified_claim_means_unverified_for_generic_oidc_and_apple() {
        assert!(!id_token_email_verified(None, None));
    }

    #[test]
    fn single_tenant_azure_email_is_trusted_without_a_claim() {
        assert!(id_token_email_verified(None, Some(SINGLE_TENANT_AZURE)));
    }

    #[test]
    fn multitenant_azure_email_without_domain_owner_proof_is_unverified() {
        assert!(!id_token_email_verified(None, Some(MULTITENANT_AZURE)));
    }

    #[test]
    fn multitenant_azure_email_with_xms_edov_true_is_verified() {
        let evidence = AzureEmailEvidence {
            domain_owner_verified: Some(true),
            ..MULTITENANT_AZURE
        };

        assert!(id_token_email_verified(None, Some(evidence)));
    }

    #[test]
    fn azure_xms_edov_false_overrides_single_tenant_trust_and_claims() {
        let evidence = AzureEmailEvidence {
            domain_owner_verified: Some(false),
            ..SINGLE_TENANT_AZURE
        };

        assert!(!id_token_email_verified(Some(true), Some(evidence)));
    }

    #[test]
    fn multitenant_azure_email_verified_claim_alone_is_not_trusted() {
        assert!(!id_token_email_verified(
            Some(true),
            Some(MULTITENANT_AZURE)
        ));
    }

    #[test]
    fn oauth_sessions_are_bound_to_the_provider_that_started_them() {
        assert_eq!(oauth_session_key(" Azure ", "abc"), "azure:abc");
        assert_ne!(
            oauth_session_key("google", "abc"),
            oauth_session_key("keycloak", "abc")
        );
    }

    #[test]
    fn azure_email_verified_claim_false_is_honoured_in_single_tenant() {
        assert!(!id_token_email_verified(
            Some(false),
            Some(SINGLE_TENANT_AZURE)
        ));
    }

    #[test]
    fn proxy_assertion_reporting_unverified_email_is_not_verified() {
        assert!(!proxy_assertion_email_verified(Some(false)));
        assert!(proxy_assertion_email_verified(Some(true)));
    }

    #[test]
    fn proxy_assertion_without_email_verified_keeps_trusting_the_proxy() {
        assert!(proxy_assertion_email_verified(None));
    }

    #[test]
    fn only_an_explicitly_verified_proxy_email_claims_an_existing_account() {
        assert!(proxy_assertion_email_link_verified(Some(true)));
        assert!(!proxy_assertion_email_link_verified(None));
        assert!(!proxy_assertion_email_link_verified(Some(false)));
    }

    #[test]
    fn proxy_assertion_is_rejected_for_providers_not_using_the_proxy() {
        assert!(ensure_proxy_assertion_expected(true).is_ok());
        assert!(matches!(
            ensure_proxy_assertion_expected(false),
            Err(AuthError::InvalidCallbackParameters)
        ));
    }

    #[test]
    fn login_without_email_passes_when_no_allow_list_is_configured() {
        assert!(ensure_email_domain_allowed(None, false, &[]).is_ok());
    }

    #[test]
    fn login_without_email_is_rejected_by_a_configured_allow_list() {
        assert!(matches!(
            ensure_email_domain_allowed(None, false, &domains(&["corp.com"])),
            Err(AuthError::EmailDomainNotAllowed { domain: None })
        ));
    }

    #[test]
    fn placeholder_email_is_rejected_by_a_configured_allow_list() {
        let placeholder = format!("subject-1@{PLACEHOLDER_EMAIL_DOMAIN}");

        assert!(matches!(
            ensure_email_domain_allowed(Some(&placeholder), true, &domains(&["corp.com"])),
            Err(AuthError::EmailDomainNotAllowed { domain: Some(_) })
        ));
    }

    #[test]
    fn unverified_email_is_rejected_by_a_configured_allow_list() {
        assert!(matches!(
            ensure_email_domain_allowed(Some("ada@corp.com"), false, &domains(&["corp.com"])),
            Err(AuthError::InvalidToken)
        ));
    }

    #[test]
    fn verified_email_in_an_allowed_domain_is_accepted_case_insensitively() {
        assert!(
            ensure_email_domain_allowed(Some("Ada@CORP.com"), true, &domains(&["corp.com"]))
                .is_ok()
        );
    }

    #[test]
    fn verified_email_outside_the_allow_list_is_rejected() {
        assert!(matches!(
            ensure_email_domain_allowed(Some("ada@evil.com"), true, &domains(&["corp.com"])),
            Err(AuthError::EmailDomainNotAllowed { domain: Some(domain) }) if domain == "evil.com"
        ));
    }

    #[test]
    fn email_without_a_domain_is_rejected_even_without_an_allow_list() {
        assert!(matches!(
            ensure_email_domain_allowed(Some("not-an-email"), true, &[]),
            Err(AuthError::EmailDomainNotAllowed { domain: None })
        ));
    }

    #[test]
    fn any_email_passes_when_no_allow_list_is_configured() {
        assert!(ensure_email_domain_allowed(Some("ada@anywhere.com"), false, &[]).is_ok());
    }

    #[test]
    fn pending_account_requires_verified_email_even_without_an_allow_list() {
        assert!(ensure_email_domain_allowed(Some("ada@corp.com"), false, &[]).is_ok());
        assert!(matches!(
            ensure_pending_account_email(Some("ada@corp.com"), false),
            Err(AuthError::InvalidToken)
        ));
    }

    #[test]
    fn pending_account_accepts_a_verified_usable_email() {
        assert!(ensure_pending_account_email(Some("Ada@CORP.com"), true).is_ok());
    }

    #[test]
    fn pending_account_rejects_missing_or_malformed_email_even_if_verified() {
        for email in [
            None,
            Some(""),
            Some("   "),
            Some("not-an-email"),
            Some("@corp.com"),
            Some("ada@"),
            Some("ada@@corp.com"),
            Some(" ada@corp.com"),
            Some("ada@corp.com "),
            Some("ada@corp.\ncom"),
            Some("ada\0@corp.com"),
        ] {
            assert!(
                matches!(
                    ensure_pending_account_email(email, true),
                    Err(AuthError::InvalidToken)
                ),
                "{email:?} must not create a pending account"
            );
        }
    }

    #[test]
    fn pending_account_rejects_placeholder_email_even_if_verified() {
        for domain in [PLACEHOLDER_EMAIL_DOMAIN, PROXY_PLACEHOLDER_EMAIL_DOMAIN] {
            let email = format!("subject@{}", domain.to_uppercase());
            assert!(matches!(
                ensure_pending_account_email(Some(&email), true),
                Err(AuthError::InvalidToken)
            ));
        }
    }

    #[test]
    fn existing_subject_domain_policy_still_allows_missing_or_unverified_email_without_allow_list()
    {
        assert!(ensure_email_domain_allowed(None, false, &[]).is_ok());
        assert!(ensure_email_domain_allowed(Some("ada@corp.com"), false, &[]).is_ok());
        assert!(matches!(
            ensure_email_domain_allowed(Some("not-an-email"), false, &[]),
            Err(AuthError::EmailDomainNotAllowed { domain: None })
        ));
    }

    #[test]
    fn verified_email_links_to_an_existing_account() {
        assert!(email_link_allowed(
            &EmailLinkingMode::VerifiedEmail,
            "ada@corp.com",
            true,
            None,
            "subject-1"
        ));
        assert!(email_link_allowed(
            &EmailLinkingMode::VerifiedEmail,
            "ada@corp.com",
            true,
            Some("subject-1"),
            "subject-1"
        ));
    }

    #[test]
    fn unverified_email_never_links_to_an_existing_account() {
        assert!(!email_link_allowed(
            &EmailLinkingMode::VerifiedEmail,
            "ada@corp.com",
            false,
            None,
            "subject-1"
        ));
    }

    #[test]
    fn disabled_email_linking_never_links() {
        assert!(!email_link_allowed(
            &EmailLinkingMode::Disabled,
            "ada@corp.com",
            true,
            None,
            "subject-1"
        ));
    }

    fn invited_user() -> users::Model {
        let now = Utc::now();
        users::Model {
            id: Uuid::new_v4(),
            status: UserStatus::Active,
            picture: None,
            email: "ada@corp.com".to_string(),
            email_verified: false,
            name: Some("Ada".to_string()),
            password: None,
            google_id: None,
            azure_id: None,
            mfa_enabled: false,
            mfa_secret: None,
            created_at: now,
            updated_at: now,
            last_login_at: now,
            password_changed_at: None,
            hd: Some("corp.com".to_string()),
            department_id: None,
            is_independent: false,
            effective_permissions: None,
            metadata: None,
            identities: None,
        }
    }

    #[test]
    fn only_a_verified_proxy_sign_in_accepts_an_unclaimed_invitation() {
        let disabled = EmailLinkingMode::Disabled;
        let mut login = keycloak_login("ada-subject", "ada@corp.com", &disabled);
        login.proxy_assertion = true;
        let invited = invited_user();
        assert!(accepts_invitation(&login, "ada@corp.com", &invited));

        let mut direct = keycloak_login("ada-subject", "ada@corp.com", &disabled);
        direct.proxy_assertion = false;
        assert!(!accepts_invitation(&direct, "ada@corp.com", &invited));

        login.email_link_verified = false;
        assert!(!accepts_invitation(&login, "ada@corp.com", &invited));
    }

    #[test]
    fn a_claimed_account_is_not_an_invitation() {
        let disabled = EmailLinkingMode::Disabled;
        let mut login = keycloak_login("ada-subject", "ada@corp.com", &disabled);
        login.proxy_assertion = true;
        let with_password = users::Model {
            password: Some("hash".to_string()),
            ..invited_user()
        };
        let with_google = users::Model {
            google_id: Some("google-subject".to_string()),
            ..invited_user()
        };
        let with_identity = users::Model {
            identities: Some(serde_json::json!({
                "keycloak": {"subject": "other-subject"}
            })),
            ..invited_user()
        };
        for user in [with_password, with_google, with_identity] {
            assert!(!accepts_invitation(&login, "ada@corp.com", &user));
        }
    }

    #[test]
    fn placeholder_email_never_links_to_an_existing_account() {
        let placeholder = format!("subject-1@{}", PLACEHOLDER_EMAIL_DOMAIN.to_uppercase());

        assert!(!email_link_allowed(
            &EmailLinkingMode::VerifiedEmail,
            &placeholder,
            true,
            None,
            "subject-1"
        ));
    }

    #[test]
    fn email_link_is_refused_when_another_subject_is_already_linked() {
        assert!(!email_link_allowed(
            &EmailLinkingMode::VerifiedEmail,
            "ada@corp.com",
            true,
            Some("subject-1"),
            "subject-2"
        ));
    }

    #[test]
    fn apple_callback_name_is_parsed_without_trusting_other_user_fields() {
        let payload = serde_json::json!({
            "name": {"firstName": " Ada ", "lastName": "Lovelace"},
            "email": "attacker-controlled@example.com"
        })
        .to_string();

        assert_eq!(
            apple_callback_display_name(Some(&payload)),
            Some("Ada Lovelace".to_string())
        );
        assert_eq!(
            apple_callback_display_name(Some(
                r#"{"name":{"firstName":"<script>","lastName":"User"}}"#
            )),
            Some("User".to_string())
        );
        assert!(apple_callback_display_name(Some("not-json")).is_none());
    }

    static NO_STARTER: GatewayStarter = GatewayStarter {
        models: Vec::new(),
        default_model: String::new(),
        default_image_gen_model: None,
    };

    fn keycloak_login<'a>(
        subject: &'a str,
        email: &'a str,
        email_linking: &'a EmailLinkingMode,
    ) -> SsoLogin<'a> {
        SsoLogin {
            provider: "keycloak",
            subject,
            email: Some(email),
            email_verified: true,
            display_name: Some("Ada Lovelace"),
            picture: None,
            hosted_domain: None,
            email_linking,
            jit_provisioning: true,
            proxy_assertion: false,
            email_link_verified: true,
            microsoft_ids: None,
            managed_starter: &NO_STARTER,
        }
    }

    #[tokio::test]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn managed_first_login_installs_atomically_and_retries_preserve_deletion() {
        let fresh = FreshDatabase::create().await;
        let linking = EmailLinkingMode::VerifiedEmail;
        let starter = GatewayStarter {
            models: vec!["anthropic/mid".into(), "gemini/image".into()],
            default_model: "anthropic/mid".into(),
            default_image_gen_model: Some("gemini/image".into()),
        };
        let mut login = keycloak_login("managed-creator", "creator@example.com", &linking);
        login.proxy_assertion = true;
        login.managed_starter = &starter;
        assert!(
            resolve_sso_user_with_attachment(&fresh.db, &login, || {
                Err(llm_plugin::ProviderError::Configuration(
                    "test invalid identity".into(),
                ))
            })
            .await
            .is_err()
        );
        assert_eq!(user_count(&fresh.db).await, 0);
        assert_eq!(
            crate::models::ai_engines::Entity::find()
                .count(&fresh.db)
                .await
                .unwrap(),
            0
        );

        let user = resolve_sso_user_with_attachment(&fresh.db, &login, || Ok(true))
            .await
            .unwrap();
        assert_eq!(role_names(&fresh.db, user.id).await, vec![ROLE_SUPER_ADMIN]);
        let engine = crate::models::ai_engines::Entity::find()
            .one(&fresh.db)
            .await
            .unwrap()
            .unwrap();
        assert!(engine.is_enabled);
        assert_eq!(engine.whitelist_models, starter.models);
        assert_eq!(engine.default_model, starter.default_model);
        assert_eq!(
            engine.default_image_gen_model,
            starter.default_image_gen_model
        );
        assert!(engine.api_key.is_none() && engine.plugin_config.is_none());

        let mut closed: crate::models::ai_engines::ActiveModel = engine.clone().into();
        closed.is_enabled = Set(false);
        closed.update(&fresh.db).await.unwrap();
        resolve_sso_user_with_attachment(&fresh.db, &login, || {
            panic!("repeat login must not reload identity")
        })
        .await
        .unwrap();
        assert!(
            !crate::models::ai_engines::Entity::find_by_id(engine.id)
                .one(&fresh.db)
                .await
                .unwrap()
                .unwrap()
                .is_enabled
        );
        crate::models::ai_engines::Entity::delete_by_id(engine.id)
            .exec(&fresh.db)
            .await
            .unwrap();
        resolve_sso_user_with_attachment(&fresh.db, &login, || {
            panic!("repeat login must not reinstall")
        })
        .await
        .unwrap();
        assert_eq!(
            crate::models::ai_engines::Entity::find()
                .count(&fresh.db)
                .await
                .unwrap(),
            0
        );
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn concurrent_managed_first_logins_install_one_engine_and_owner() {
        let fresh = FreshDatabase::create().await;
        let holder = fresh.db.begin().await.unwrap();
        lock_first_user_bootstrap(&holder).await.unwrap();
        let logins: Vec<_> = (0..2)
            .map(|_| {
                let db = fresh.db.clone();
                tokio::spawn(async move {
                    let linking = EmailLinkingMode::VerifiedEmail;
                    let mut login = keycloak_login("managed-race", "creator@example.com", &linking);
                    login.proxy_assertion = true;
                    resolve_sso_user_with_attachment(&db, &login, || Ok(true))
                        .await
                        .unwrap()
                        .id
                })
            })
            .collect();
        wait_for_bootstrap_lock_waiters(&fresh.db, 2).await;
        holder.commit().await.unwrap();
        let mut ids = Vec::new();
        for task in logins {
            ids.push(
                tokio::time::timeout(std::time::Duration::from_secs(20), task)
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        assert_eq!(ids[0], ids[1]);
        assert_eq!(user_count(&fresh.db).await, 1);
        assert_eq!(role_names(&fresh.db, ids[0]).await, vec![ROLE_SUPER_ADMIN]);
        assert_eq!(
            crate::models::ai_engines::Entity::find()
                .count(&fresh.db)
                .await
                .unwrap(),
            1
        );
        fresh.remove().await;
    }

    async fn user_count(db: &DatabaseConnection) -> u64 {
        users::Entity::find().count(db).await.expect("user count")
    }

    async fn role_names(db: &DatabaseConnection, user_id: Uuid) -> Vec<String> {
        AuthorizationService::new(db)
            .user_roles_map(&[user_id])
            .await
            .expect("user roles")
            .remove(&user_id)
            .unwrap_or_default()
    }

    async fn wait_for_bootstrap_lock_waiters(db: &DatabaseConnection, expected: i64) {
        let query = sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS n FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        );
        for _ in 0..200 {
            let waiting = db
                .query_one(query.clone())
                .await
                .expect("lock waiters")
                .map(|row| row.try_get::<i64>("", "n").expect("waiter count"))
                .unwrap_or_default();
            if waiting == expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{expected} logins never queued on the first-user bootstrap lock");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn concurrent_first_logins_of_one_identity_create_one_super_admin() {
        let fresh = FreshDatabase::create().await;
        let db = fresh.db.clone();
        // Holding the bootstrap lock lets both logins finish their unlocked lookup and queue
        // on it together, which is the interleaving that used to insert two rows.
        let holder = db.begin().await.expect("lock holder");
        lock_first_user_bootstrap(&holder)
            .await
            .expect("hold bootstrap lock");
        let logins: Vec<_> = (0..2)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move {
                    let linking = EmailLinkingMode::VerifiedEmail;
                    resolve_sso_user(
                        &db,
                        &keycloak_login("race-subject", "race@example.com", &linking),
                    )
                    .await
                    .map(|user| user.id)
                })
            })
            .collect();
        wait_for_bootstrap_lock_waiters(&db, 2).await;
        holder.commit().await.expect("release bootstrap lock");
        let mut ids = Vec::new();
        for login in logins {
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(20), login)
                .await
                .expect("no login may hang")
                .expect("login task");
            ids.push(outcome.expect("both racing first logins sign in"));
        }

        assert_eq!(ids[0], ids[1], "both callbacks resolve to one account");
        assert_eq!(user_count(&db).await, 1, "exactly one user row");
        let owner = users::Entity::find_by_id(ids[0])
            .one(&db)
            .await
            .expect("owner lookup")
            .expect("owner row");
        assert_eq!(owner.status, UserStatus::Active);
        assert_eq!(role_names(&db, owner.id).await, vec![ROLE_SUPER_ADMIN]);

        let linking = EmailLinkingMode::VerifiedEmail;
        let later = resolve_sso_user(
            &db,
            &keycloak_login("race-subject", "race@example.com", &linking),
        )
        .await
        .expect("a later login signs the owner in");
        assert_eq!(later.id, owner.id);
        assert_eq!(user_count(&db).await, 1);
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_missing_role_rolls_back_the_new_account() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let linking = EmailLinkingMode::VerifiedEmail;
        let rename_role =
            |from: &str, to: &str| format!("UPDATE roles SET name = '{to}' WHERE name = '{from}'");

        db.execute_unprepared(&rename_role(
            ROLE_SUPER_ADMIN,
            "Super Admin (hidden by test)",
        ))
        .await
        .expect("hide Super Admin role");
        let owner_login = keycloak_login("owner-subject", "owner@example.com", &linking);
        assert!(matches!(
            resolve_sso_user(db, &owner_login).await,
            Err(AuthError::ServiceTemporarilyUnavailable)
        ));
        assert_eq!(user_count(db).await, 0, "no role-less owner is committed");

        db.execute_unprepared(&rename_role(
            "Super Admin (hidden by test)",
            ROLE_SUPER_ADMIN,
        ))
        .await
        .expect("restore Super Admin role");
        let owner = resolve_sso_user(db, &owner_login)
            .await
            .expect("first login once the role exists");
        assert_eq!(role_names(db, owner.id).await, vec![ROLE_SUPER_ADMIN]);

        db.execute_unprepared(&rename_role(ROLE_USER, "User (hidden by test)"))
            .await
            .expect("hide User role");
        assert!(matches!(
            resolve_sso_user(
                db,
                &keycloak_login("member-subject", "member@example.com", &linking)
            )
            .await,
            Err(AuthError::ServiceTemporarilyUnavailable)
        ));
        assert_eq!(
            user_count(db).await,
            1,
            "no role-less pending user is committed"
        );
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_mixed_case_email_links_the_bootstrapped_owner() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        crate::services::owner_bootstrap::ensure_bootstrap_super_admin(
            db,
            Some("Owner@Example.com"),
        )
        .await
        .expect("bootstrap owner");
        let owner = users::Entity::find()
            .one(db)
            .await
            .expect("owner lookup")
            .expect("bootstrapped owner");
        assert_eq!(owner.email, "owner@example.com");

        let linking = EmailLinkingMode::VerifiedEmail;
        let user = resolve_sso_user(
            db,
            &keycloak_login("owner-subject", "OWNER@example.COM", &linking),
        )
        .await
        .expect("owner signs in with IdP casing");
        assert_eq!(user.id, owner.id);
        assert_eq!(user_count(db).await, 1, "no duplicate pending account");
        let linked = users::Entity::find_by_id(owner.id)
            .one(db)
            .await
            .expect("owner lookup")
            .expect("owner row")
            .identity_for("keycloak")
            .expect("keycloak identity linked");
        assert_eq!(linked.subject, "owner-subject");
        assert_eq!(role_names(db, owner.id).await, vec![ROLE_SUPER_ADMIN]);
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_deleted_account_is_refused_instead_of_reprovisioned() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        crate::services::owner_bootstrap::ensure_bootstrap_super_admin(
            db,
            Some("owner@example.com"),
        )
        .await
        .expect("bootstrap owner");
        let linking = EmailLinkingMode::VerifiedEmail;
        let login = keycloak_login("ada-subject", "ada@example.com", &linking);
        assert!(matches!(
            resolve_sso_user(db, &login).await,
            Err(AuthError::AccountPendingApproval)
        ));
        let ada = users::Entity::find()
            .filter(users::Column::Email.eq("ada@example.com"))
            .one(db)
            .await
            .expect("ada lookup")
            .expect("ada row");
        let mut deleted: users::ActiveModel = ada.into();
        deleted.status = Set(UserStatus::Deleted);
        deleted.update(db).await.expect("delete ada");

        assert!(matches!(
            resolve_sso_user(db, &login).await,
            Err(AuthError::AccountDeactivated)
        ));
        let mut other_subject = keycloak_login("ada-new-subject", "Ada@Example.com", &linking);
        other_subject.email_link_verified = true;
        assert!(matches!(
            resolve_sso_user(db, &other_subject).await,
            Err(AuthError::AccountDeactivated)
        ));
        let renamed = keycloak_login("ada-subject", "ada.lovelace@example.com", &linking);
        assert!(
            matches!(
                resolve_sso_user(db, &renamed).await,
                Err(AuthError::AccountDeactivated)
            ),
            "a new email at the identity provider is still the same removed person"
        );
        assert_eq!(user_count(db).await, 2);
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_proxy_sign_in_accepts_an_invitation_when_email_linking_is_disabled() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        crate::services::owner_bootstrap::ensure_bootstrap_super_admin(
            db,
            Some("owner@example.com"),
        )
        .await
        .expect("bootstrap owner");
        for email in ["ada@example.com", "grace@example.com"] {
            let invited: users::ActiveModel = users::Model {
                email: email.to_string(),
                ..invited_user()
            }
            .into();
            invited.insert(db).await.expect("invite");
        }
        let disabled = EmailLinkingMode::Disabled;

        let mut direct = keycloak_login("grace-subject", "grace@example.com", &disabled);
        direct.jit_provisioning = false;
        assert!(matches!(
            resolve_sso_user(db, &direct).await,
            Err(AuthError::InvalidToken)
        ));

        let mut proxy = keycloak_login("ada-subject", "ada@example.com", &disabled);
        proxy.proxy_assertion = true;
        proxy.jit_provisioning = false;
        let ada = resolve_sso_user(db, &proxy)
            .await
            .expect("invitation accepted");
        assert_eq!(ada.email, "ada@example.com");
        let linked = users::Entity::find_by_id(ada.id)
            .one(db)
            .await
            .expect("ada lookup")
            .expect("ada row");
        assert_eq!(
            linked
                .identity_for("keycloak")
                .map(|identity| identity.subject),
            Some("ada-subject".to_string())
        );
        assert_eq!(
            resolve_sso_user(db, &proxy)
                .await
                .expect("repeat sign-in")
                .id,
            ada.id
        );

        let mut impostor = keycloak_login("other-subject", "Ada@Example.com", &disabled);
        impostor.proxy_assertion = true;
        impostor.jit_provisioning = false;
        assert!(matches!(
            resolve_sso_user(db, &impostor).await,
            Err(AuthError::InvalidToken)
        ));
        assert_eq!(user_count(db).await, 3);
        fresh.remove().await;
    }

    // A second waiter on the same row queues on its tuple lock behind the first.
    async fn wait_for_row_lock_waiters(db: &DatabaseConnection, expected: i64) {
        let query = sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COUNT(*) AS n FROM pg_locks WHERE locktype IN ('transactionid', 'tuple') \
             AND NOT granted \
             AND pid IN (SELECT pid FROM pg_stat_activity WHERE datname = current_database())",
        );
        for _ in 0..200 {
            let waiting = db
                .query_one(query.clone())
                .await
                .expect("lock waiters")
                .map(|row| row.try_get::<i64>("", "n").expect("waiter count"))
                .unwrap_or_default();
            if waiting == expected {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{expected} logins never queued on the row lock");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn an_invitation_whose_email_changes_during_sign_in_stays_unclaimed() {
        let fresh = FreshDatabase::create().await;
        let db = fresh.db.clone();
        crate::services::owner_bootstrap::ensure_bootstrap_super_admin(
            &db,
            Some("owner@example.com"),
        )
        .await
        .expect("bootstrap owner");
        let invited: users::ActiveModel = users::Model {
            email: "ada@example.com".to_string(),
            ..invited_user()
        }
        .into();
        let ada = invited.insert(&db).await.expect("invite");

        // The admin's correction holds the row while the login finds it by the old address.
        let admin = db.begin().await.expect("admin edit");
        let row = users::Entity::find_by_id(ada.id)
            .lock_exclusive()
            .one(&admin)
            .await
            .expect("lock invite")
            .expect("invite row");
        let mut corrected: users::ActiveModel = row.into();
        corrected.email = Set("ada.byron@example.com".to_string());
        corrected.update(&admin).await.expect("correct email");

        let login_db = db.clone();
        let sign_in = tokio::spawn(async move {
            let disabled = EmailLinkingMode::Disabled;
            let mut proxy = keycloak_login("ada-subject", "ada@example.com", &disabled);
            proxy.proxy_assertion = true;
            proxy.jit_provisioning = false;
            resolve_sso_user(&login_db, &proxy)
                .await
                .map(|user| user.id)
        });
        wait_for_row_lock_waiters(&db, 1).await;
        admin.commit().await.expect("commit correction");

        assert!(matches!(
            sign_in.await.expect("sign-in task"),
            Err(AuthError::SsoJitProvisioningDisabled { .. })
        ));
        let unclaimed = users::Entity::find_by_id(ada.id)
            .one(&db)
            .await
            .expect("ada lookup")
            .expect("ada row");
        assert!(unclaimed.identity_map().is_empty());
        assert_eq!(user_count(&db).await, 2);

        let disabled = EmailLinkingMode::Disabled;
        let mut corrected_login = keycloak_login("ada-subject", "ada.byron@example.com", &disabled);
        corrected_login.proxy_assertion = true;
        corrected_login.jit_provisioning = false;
        assert_eq!(
            resolve_sso_user(&db, &corrected_login)
                .await
                .expect("the corrected address accepts the invitation")
                .id,
            ada.id
        );
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_proxy_email_without_explicit_verification_cannot_claim_an_account() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        crate::services::owner_bootstrap::ensure_bootstrap_super_admin(
            db,
            Some("owner@example.com"),
        )
        .await
        .expect("bootstrap owner");

        let linking = EmailLinkingMode::VerifiedEmail;
        let mut login = keycloak_login("proxy-subject", "owner@example.com", &linking);
        login.proxy_assertion = true;
        login.email_link_verified = false;
        assert!(matches!(
            resolve_sso_user(db, &login).await,
            Err(AuthError::InvalidToken)
        ));

        login.email_link_verified = true;
        let owner = resolve_sso_user(db, &login)
            .await
            .expect("explicitly verified proxy email links the owner");
        assert_eq!(owner.email, "owner@example.com");
        assert_eq!(user_count(db).await, 1);
        fresh.remove().await;
    }

    const TENANT: &str = "11111111-2222-4333-8444-555555555555";
    const OBJECT: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";

    // Email linking off and no self-registration, as on hosted workspaces.
    fn hosted_login(
        provider: &'static str,
        subject: &'static str,
        email: &'static str,
    ) -> SsoLogin<'static> {
        static DISABLED: EmailLinkingMode = EmailLinkingMode::Disabled;
        SsoLogin {
            provider,
            jit_provisioning: false,
            ..keycloak_login(subject, email, &DISABLED)
        }
    }

    async fn reload(db: &DatabaseConnection, id: Uuid) -> users::Model {
        users::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("user lookup")
            .expect("user row")
    }

    async fn insert_user(db: &DatabaseConnection, user: users::Model) {
        let user: users::ActiveModel = user.into();
        user.insert(db).await.expect("insert user");
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_microsoft_account_follows_the_provider_between_apps() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let ids = MicrosoftIds::new(TENANT, OBJECT).expect("ids");
        let proxy = |ids| SsoLogin {
            proxy_assertion: true,
            microsoft_ids: ids,
            ..hosted_login("azure", "proxy-subject", "ada@acme.com")
        };
        let ada = resolve_sso_user_with_attachment(db, &proxy(None), || Ok(false))
            .await
            .expect("first sign-in through a proxy that sends no IDs");
        insert_user(
            db,
            users::Model {
                email: "grace@acme.com".to_string(),
                identities: Some(serde_json::json!({ "azure": { "subject": "grace-proxy" } })),
                ..invited_user()
            },
        )
        .await;
        let stored = |user: users::Model| user.identity_for("azure").expect("azure identity");

        // 1, 7: the proxy's IDs are stored, and one without them leaves them.
        for sent in [Some(&ids), None] {
            assert_eq!(resolve_sso_user(db, &proxy(sent)).await.unwrap().id, ada.id);
            let identity = stored(reload(db, ada.id).await);
            assert_eq!(identity.microsoft_ids().as_ref(), Some(&ids));
        }

        // 2: the organization's own app issues another subject.
        let own_app = SsoLogin {
            microsoft_ids: Some(&ids),
            ..hosted_login("azure", "own-app-subject", "ada@acme.com")
        };
        assert_eq!(resolve_sso_user(db, &own_app).await.unwrap().id, ada.id);
        let relinked = reload(db, ada.id).await;
        assert_eq!(relinked.azure_id.as_deref(), Some("own-app-subject"));
        assert_eq!(stored(relinked).subject, "own-app-subject");
        assert_eq!(role_names(db, ada.id).await, vec![ROLE_SUPER_ADMIN]);

        // 3: and back.
        assert_eq!(
            resolve_sso_user(db, &proxy(Some(&ids))).await.unwrap().id,
            ada.id
        );
        assert_eq!(stored(reload(db, ada.id).await).subject, "proxy-subject");

        // 4, 5: the same object ID in another tenant, with Ada's email, is someone else.
        let other_tenant =
            MicrosoftIds::new("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee", OBJECT).expect("ids");
        let before = reload(db, ada.id).await;
        let intruder = SsoLogin {
            microsoft_ids: Some(&other_tenant),
            ..hosted_login("azure", "intruder-subject", "ada@acme.com")
        };
        assert!(matches!(
            resolve_sso_user(db, &intruder).await,
            Err(AuthError::InvalidToken)
        ));
        assert_eq!(reload(db, ada.id).await, before);
        assert!(matches!(
            resolve_sso_user(db, &proxy(Some(&other_tenant))).await,
            Err(AuthError::InvalidToken)
        ));
        assert_eq!(reload(db, ada.id).await, before);

        // 6: an account without stored IDs is refused after a switch, as before.
        let grace_ids =
            MicrosoftIds::new(TENANT, "77777777-8888-4999-8aaa-bbbbbbbbbbbb").expect("ids");
        let grace = SsoLogin {
            microsoft_ids: Some(&grace_ids),
            ..hosted_login("azure", "grace-own-app", "grace@acme.com")
        };
        assert!(matches!(
            resolve_sso_user(db, &grace).await,
            Err(AuthError::InvalidToken)
        ));
        assert_eq!(user_count(db).await, 2);
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn microsoft_relink_refuses_ambiguous_identity() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let ids = MicrosoftIds::new(TENANT, OBJECT).expect("ids");
        for (email, subject) in [("ada@acme.com", "proxy-sub"), ("grace@acme.com", "own-sub")] {
            insert_user(
                db,
                users::Model {
                    email: email.to_string(),
                    identities: Some(serde_json::json!({ "azure": {
                    "subject": subject, "tenantId": TENANT, "objectId": OBJECT
                } })),
                    ..invited_user()
                },
            )
            .await;
        }
        for subject in ["own-sub", "new-sub"] {
            let login = SsoLogin {
                microsoft_ids: Some(&ids),
                ..hosted_login("azure", subject, "grace@acme.com")
            };
            assert!(matches!(
                resolve_sso_user(db, &login).await,
                Err(AuthError::InvalidToken)
            ));
        }
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_microsoft_subject_and_ids_of_two_accounts_open_neither() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let by_subject = users::Model {
            email: "ada@acme.com".to_string(),
            azure_id: Some("proxy-sub".to_string()),
            identities: Some(serde_json::json!({ "azure": { "subject": "proxy-sub" } })),
            ..invited_user()
        };
        let by_ids = users::Model {
            email: "ada.lovelace@acme.com".to_string(),
            azure_id: Some("own-sub".to_string()),
            identities: Some(serde_json::json!({ "azure": {
                "subject": "own-sub", "tenantId": TENANT, "objectId": OBJECT
            }})),
            ..invited_user()
        };
        let accounts = [by_subject.id, by_ids.id];
        insert_user(db, by_subject).await;
        insert_user(db, by_ids).await;
        let before = [reload(db, accounts[0]).await, reload(db, accounts[1]).await];
        let ids = MicrosoftIds::new(TENANT, OBJECT).expect("ids");
        let login = SsoLogin {
            microsoft_ids: Some(&ids),
            ..hosted_login("azure", "proxy-sub", "ada@acme.com")
        };
        assert!(matches!(
            resolve_sso_user(db, &login).await,
            Err(AuthError::InvalidToken)
        ));
        let after = [reload(db, accounts[0]).await, reload(db, accounts[1]).await];
        assert_eq!(after, before);
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_relink_to_a_subject_a_deleted_account_holds_succeeds() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        let deleted = users::Model {
            status: UserStatus::Deleted,
            email: "ada@acme.com".to_string(),
            azure_id: Some("own-sub".to_string()),
            ..invited_user()
        };
        let live = users::Model {
            email: "ada@acme.com".to_string(),
            azure_id: Some("proxy-sub".to_string()),
            identities: Some(serde_json::json!({ "azure": {
                "subject": "proxy-sub", "tenantId": TENANT, "objectId": OBJECT
            }})),
            ..invited_user()
        };
        let (deleted_id, live_id) = (deleted.id, live.id);
        insert_user(db, deleted).await;
        insert_user(db, live).await;
        let before = reload(db, deleted_id).await;
        let ids = MicrosoftIds::new(TENANT, OBJECT).expect("ids");
        let login = SsoLogin {
            microsoft_ids: Some(&ids),
            ..hosted_login("azure", "own-sub", "ada@acme.com")
        };
        for _ in 0..2 {
            assert_eq!(resolve_sso_user(db, &login).await.unwrap().id, live_id);
        }
        let relinked = reload(db, live_id).await;
        assert_eq!(relinked.identity_for("azure").unwrap().subject, "own-sub");
        assert_eq!(relinked.azure_id, None);
        assert_eq!(reload(db, deleted_id).await, before);
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_deleted_person_signs_in_again_only_once_invited_again() {
        let ids = MicrosoftIds::new(TENANT, OBJECT).expect("ids");
        for (provider, microsoft_ids) in [("google", None), ("azure", None), ("azure", Some(&ids))]
        {
            let fresh = FreshDatabase::create().await;
            let db = &fresh.db;
            let login = SsoLogin {
                proxy_assertion: true,
                jit_provisioning: true,
                microsoft_ids,
                ..hosted_login(provider, "ada-subject", "ada@acme.com")
            };
            let removed = resolve_sso_user_with_attachment(db, &login, || Ok(false))
                .await
                .expect("first sign-in, which is the Super Admin");
            let mut deleted: users::ActiveModel = removed.into();
            deleted.status = Set(UserStatus::Deleted);
            let deleted = deleted.update(db).await.expect("delete");

            assert!(matches!(
                resolve_sso_user(db, &login).await,
                Err(AuthError::AccountDeactivated)
            ));
            assert_eq!(user_count(db).await, 1);

            let invited = users::Model {
                email: "ada@acme.com".to_string(),
                ..invited_user()
            };
            let invited_id = invited.id;
            insert_user(db, invited).await;
            for _ in 0..2 {
                let user = resolve_sso_user(db, &login)
                    .await
                    .unwrap_or_else(|error| panic!("{provider}: {error:?}"));
                assert_eq!(user.id, invited_id, "{provider}");
            }
            let accepted = reload(db, invited_id).await;
            let identity = accepted.identity_for(provider).expect("linked identity");
            assert_eq!(identity.subject, "ada-subject");
            assert_eq!(identity.microsoft_ids().as_ref(), microsoft_ids);
            assert!(role_names(db, invited_id).await.is_empty());
            assert_eq!(reload(db, deleted.id).await, deleted);
            fresh.remove().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_deleted_microsoft_account_stays_deleted_after_a_switch() {
        let fresh = FreshDatabase::create().await;
        let db = &fresh.db;
        insert_user(
            db,
            users::Model {
                status: UserStatus::Deleted,
                email: "ada@acme.com".to_string(),
                azure_id: Some("proxy-subject".to_string()),
                identities: Some(serde_json::json!({ "azure": {
                    "subject": "proxy-subject", "tenantId": TENANT, "objectId": OBJECT
                }})),
                ..invited_user()
            },
        )
        .await;
        let ids = MicrosoftIds::new(TENANT, OBJECT).expect("ids");
        // A new email gets past the deleted account's address; its IDs don't.
        let login = SsoLogin {
            microsoft_ids: Some(&ids),
            jit_provisioning: true,
            ..hosted_login("azure", "own-app-subject", "ada.lovelace@acme.com")
        };
        assert!(matches!(
            resolve_sso_user(db, &login).await,
            Err(AuthError::AccountDeactivated)
        ));
        assert_eq!(user_count(db).await, 1);
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn a_microsoft_sign_in_waiting_on_the_row_honors_deletion() {
        let fresh = FreshDatabase::create().await;
        let db = fresh.db.clone();
        let ids = MicrosoftIds::new(TENANT, OBJECT).expect("ids");
        let proxy = SsoLogin {
            proxy_assertion: true,
            microsoft_ids: Some(&ids),
            ..hosted_login("azure", "proxy-subject", "ada@acme.com")
        };
        let user = resolve_sso_user_with_attachment(&db, &proxy, || Ok(false))
            .await
            .expect("owner");
        let admin = db.begin().await.expect("account change");
        users::ActiveModel {
            id: Set(user.id),
            status: Set(UserStatus::Deleted),
            ..Default::default()
        }
        .update(&admin)
        .await
        .expect("soft delete");
        let login_db = db.clone();
        let pending = tokio::spawn(async move {
            let own_app = SsoLogin {
                microsoft_ids: Some(&ids),
                ..hosted_login("azure", "own-app-subject", "ada@acme.com")
            };
            resolve_sso_user(&login_db, &own_app).await
        });
        wait_for_row_lock_waiters(&db, 1).await;
        admin.commit().await.expect("finish deletion");
        assert!(matches!(
            pending.await.expect("sign-in task"),
            Err(AuthError::InvalidToken)
        ));
        assert_eq!(user_count(&db).await, 1);
        let deleted = reload(&db, user.id).await;
        assert_eq!(deleted.status, UserStatus::Deleted);
        assert_eq!(deleted.azure_id.as_deref(), Some("proxy-subject"));
        fresh.remove().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs GRENGIN_SECURITY_TEST_DATABASE_URL (disposable database)"]
    async fn concurrent_first_sign_ins_after_a_switch_relink_one_account() {
        let fresh = FreshDatabase::create().await;
        let db = fresh.db.clone();
        let ids = MicrosoftIds::new(TENANT, OBJECT).expect("ids");
        let proxy = SsoLogin {
            proxy_assertion: true,
            microsoft_ids: Some(&ids),
            ..hosted_login("azure", "proxy-subject", "ada@acme.com")
        };
        let ada = resolve_sso_user_with_attachment(&db, &proxy, || Ok(false))
            .await
            .expect("owner");
        // Holding Ada's row lets both sign-ins find her by her IDs before either re-links her.
        let holder = db.begin().await.expect("lock holder");
        users::Entity::find_by_id(ada.id)
            .lock_exclusive()
            .one(&holder)
            .await
            .expect("hold row");
        let sign_ins: Vec<_> = (0..2)
            .map(|_| {
                let (db, ids) = (db.clone(), ids.clone());
                tokio::spawn(async move {
                    let own_app = SsoLogin {
                        microsoft_ids: Some(&ids),
                        ..hosted_login("azure", "own-app-subject", "ada@acme.com")
                    };
                    resolve_sso_user(&db, &own_app).await.map(|user| user.id)
                })
            })
            .collect();
        wait_for_row_lock_waiters(&db, 2).await;
        holder.commit().await.expect("release row");
        for sign_in in sign_ins {
            let id = tokio::time::timeout(std::time::Duration::from_secs(20), sign_in)
                .await
                .expect("no sign-in may hang")
                .expect("sign-in task");
            assert_eq!(id.expect("both sign-ins complete"), ada.id);
        }
        assert_eq!(user_count(&db).await, 1);
        let relinked = reload(&db, ada.id).await;
        assert_eq!(relinked.azure_id.as_deref(), Some("own-app-subject"));
        assert_eq!(
            relinked.identity_for("azure").unwrap().subject,
            "own-app-subject"
        );
        fresh.remove().await;
    }
}
