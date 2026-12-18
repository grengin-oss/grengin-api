// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{collections::HashMap, fmt};

use chrono::{DateTime, Duration, Utc};
use openidconnect::{RequestTokenError, StandardErrorResponse, core::CoreErrorResponseType};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, QuerySelect,
    sea_query::OnConflict,
};
use uuid::Uuid;

use crate::{
    dto::admin_sso_providers::{SsoHealthReason, SsoHealthStatus, SsoProviderHealth},
    models::{sso_provider_health, sso_providers},
};

// A secret this close to its expiry date already needs a new one.
const EXPIRY_WARNING_DAYS: i64 = 30;

// Microsoft's code for an expired client secret, inside its `invalid_client` description.
const AZURE_SECRET_EXPIRED: &str = "AADSTS7000222";

// Why the provider, not the person, made a sign-in fail. Stored by its code. Only failures of the
// server-to-server token request count: anyone can start a sign-in and send the callback an error
// or a made-up code, so those must not move an admin-facing health signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInFailure {
    ClientSecretExpired,
    ClientCredentialsRejected,
    ClientNotAuthorized,
    RedirectUriMismatch,
    ProviderUnreachable,
    ProviderError,
    TokenVerificationFailed,
}

const FAILURES: [SignInFailure; 7] = [
    SignInFailure::ClientSecretExpired,
    SignInFailure::ClientCredentialsRejected,
    SignInFailure::ClientNotAuthorized,
    SignInFailure::RedirectUriMismatch,
    SignInFailure::ProviderUnreachable,
    SignInFailure::ProviderError,
    SignInFailure::TokenVerificationFailed,
];

impl SignInFailure {
    fn code(self) -> &'static str {
        match self {
            Self::ClientSecretExpired => "client_secret_expired",
            Self::ClientCredentialsRejected => "client_credentials_rejected",
            Self::ClientNotAuthorized => "client_not_authorized",
            Self::RedirectUriMismatch => "redirect_uri_mismatch",
            Self::ProviderUnreachable => "provider_unreachable",
            Self::ProviderError => "provider_error",
            Self::TokenVerificationFailed => "token_verification_failed",
        }
    }

    fn reason(self) -> SsoHealthReason {
        match self {
            Self::ClientSecretExpired => SsoHealthReason::ClientSecretExpired,
            Self::ClientCredentialsRejected => SsoHealthReason::ClientCredentialsRejected,
            Self::ClientNotAuthorized => SsoHealthReason::ClientNotAuthorized,
            Self::RedirectUriMismatch => SsoHealthReason::RedirectUriMismatch,
            Self::ProviderUnreachable => SsoHealthReason::ProviderUnreachable,
            Self::ProviderError => SsoHealthReason::ProviderError,
            Self::TokenVerificationFailed => SsoHealthReason::TokenVerificationFailed,
        }
    }

    // The provider is answering but turns the workspace away: nobody can sign in until an admin
    // changes something. The rest may pass on their own.
    fn blocks_sign_in(self) -> bool {
        matches!(
            self,
            Self::ClientSecretExpired
                | Self::ClientCredentialsRejected
                | Self::ClientNotAuthorized
                | Self::RedirectUriMismatch
        )
    }

    pub fn from_token_exchange<RE: std::error::Error + 'static>(
        error: &RequestTokenError<RE, StandardErrorResponse<CoreErrorResponseType>>,
    ) -> Option<Self> {
        match error {
            RequestTokenError::ServerResponse(response) => {
                let description = response.error_description().map(String::as_str);
                match response.error() {
                    CoreErrorResponseType::InvalidClient
                        if description.is_some_and(|text| text.contains(AZURE_SECRET_EXPIRED)) =>
                    {
                        Some(Self::ClientSecretExpired)
                    }
                    CoreErrorResponseType::InvalidClient => Some(Self::ClientCredentialsRejected),
                    CoreErrorResponseType::UnauthorizedClient => Some(Self::ClientNotAuthorized),
                    CoreErrorResponseType::Extension(code) if code == "redirect_uri_mismatch" => {
                        Some(Self::RedirectUriMismatch)
                    }
                    // An expired or reused code is the person's sign-in, not the provider.
                    _ => None,
                }
            }
            RequestTokenError::Request(_) => Some(Self::ProviderUnreachable),
            RequestTokenError::Parse(..) | RequestTokenError::Other(_) => Some(Self::ProviderError),
        }
    }
}

impl fmt::Display for SignInFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl TryFrom<String> for SignInFailure {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        FAILURES
            .into_iter()
            .find(|failure| failure.code() == value)
            .ok_or(value)
    }
}

// Sign-in goes on whatever happens here: health is a report, not a gate.
pub async fn record_sign_in<C: ConnectionTrait>(
    db: &C,
    provider: &str,
    outcome: Result<(), SignInFailure>,
) {
    if let Err(error) = try_record_sign_in(db, provider, outcome).await {
        eprintln!("SSO provider health not recorded for {provider}: {error}");
    }
}

async fn try_record_sign_in<C: ConnectionTrait>(
    db: &C,
    provider: &str,
    outcome: Result<(), SignInFailure>,
) -> Result<(), sea_orm::DbErr> {
    let provider_id: Option<Uuid> = sso_providers::Entity::find()
        .select_only()
        .column(sso_providers::Column::Id)
        .filter(sso_providers::Column::Provider.eq(provider.trim().to_ascii_lowercase()))
        .into_tuple()
        .one(db)
        .await?;
    let Some(provider_id) = provider_id else {
        return Ok(());
    };
    let now = Utc::now();
    let mut row = sso_provider_health::ActiveModel {
        provider_id: Set(provider_id),
        updated_at: Set(now),
        ..Default::default()
    };
    let columns = match outcome {
        Ok(()) => {
            row.last_success_at = Set(Some(now));
            vec![
                sso_provider_health::Column::LastSuccessAt,
                sso_provider_health::Column::UpdatedAt,
            ]
        }
        Err(failure) => {
            row.last_failure_at = Set(Some(now));
            row.last_failure_reason = Set(Some(failure.to_string()));
            vec![
                sso_provider_health::Column::LastFailureAt,
                sso_provider_health::Column::LastFailureReason,
                sso_provider_health::Column::UpdatedAt,
            ]
        }
    };
    sso_provider_health::Entity::insert(row)
        .on_conflict(
            OnConflict::column(sso_provider_health::Column::ProviderId)
                .update_columns(columns)
                .to_owned(),
        )
        .exec_without_returning(db)
        .await
        .map(|_| ())
}

// New credentials make the last failure history: it was about the ones they replace.
pub async fn forget_failures<C: ConnectionTrait>(db: &C, provider_id: Uuid) {
    let result = sso_provider_health::Entity::update_many()
        .col_expr(
            sso_provider_health::Column::LastFailureAt,
            sea_orm::sea_query::Expr::value(Option::<DateTime<Utc>>::None),
        )
        .col_expr(
            sso_provider_health::Column::LastFailureReason,
            sea_orm::sea_query::Expr::value(Option::<String>::None),
        )
        .filter(sso_provider_health::Column::ProviderId.eq(provider_id))
        .exec(db)
        .await;
    if let Err(error) = result {
        eprintln!("SSO provider health not reset: {error}");
    }
}

pub async fn load_health<C: ConnectionTrait>(
    db: &C,
) -> Result<HashMap<Uuid, sso_provider_health::Model>, sea_orm::DbErr> {
    Ok(sso_provider_health::Entity::find()
        .all(db)
        .await?
        .into_iter()
        .map(|row| (row.provider_id, row))
        .collect())
}

pub struct HealthInputs<'a> {
    pub provider: &'a sso_providers::Model,
    pub recorded: Option<&'a sso_provider_health::Model>,
    pub setup_complete: bool,
    pub loaded: bool,
    pub now: DateTime<Utc>,
}

fn current_failure(recorded: Option<&sso_provider_health::Model>) -> Option<SignInFailure> {
    recorded
        .filter(|row| row.last_failure_at > row.last_success_at)
        .and_then(|row| row.last_failure_reason.clone())
        .and_then(|code| SignInFailure::try_from(code).ok())
}

// The proxy's secret is Grengin's own; an expiry entered for the workspace's client doesn't apply.
fn secret_expiry(provider: &sso_providers::Model) -> Option<DateTime<Utc>> {
    provider
        .client_secret_expires_at
        .filter(|_| !provider.use_grengin_proxy)
}

// Sign-in is known not to work: the secret has expired, or since the last success the provider
// turned the workspace away. Pass no record when the change replaces the credentials it was about.
pub fn sign_in_known_broken(
    provider: &sso_providers::Model,
    recorded: Option<&sso_provider_health::Model>,
    now: DateTime<Utc>,
) -> bool {
    secret_expiry(provider).is_some_and(|at| at <= now)
        || current_failure(recorded).is_some_and(SignInFailure::blocks_sign_in)
}

pub fn provider_health(inputs: HealthInputs<'_>) -> SsoProviderHealth {
    let HealthInputs {
        provider,
        recorded,
        setup_complete,
        loaded,
        now,
    } = inputs;
    let last_sign_in_at = recorded.and_then(|row| row.last_success_at);
    let last_failure_at = recorded.and_then(|row| row.last_failure_at);
    let current_failure = current_failure(recorded);
    let expires_at = secret_expiry(provider);
    let day = |at: DateTime<Utc>| at.format("%-d %b %Y").to_string();

    let (status, reason, message) = if provider.is_enabled && !loaded {
        (
            SsoHealthStatus::Error,
            SsoHealthReason::ProviderUnavailable,
            "Grengin couldn't start this provider's sign-in, so people can't sign in with it."
                .to_string(),
        )
    } else if let Some(at) = expires_at.filter(|at| *at <= now) {
        (
            SsoHealthStatus::Error,
            SsoHealthReason::ClientSecretExpired,
            format!(
                "The client secret expired on {}; people can't sign in.",
                day(at)
            ),
        )
    } else if let Some(failure) = current_failure {
        let status = if failure.blocks_sign_in() {
            SsoHealthStatus::Error
        } else {
            SsoHealthStatus::NeedsAttention
        };
        (status, failure.reason(), failure_message(failure))
    } else if !setup_complete {
        (
            SsoHealthStatus::NeedsAttention,
            SsoHealthReason::SetupIncomplete,
            "Setup isn't finished, so this provider can't be enabled yet.".to_string(),
        )
    } else if let Some(at) =
        expires_at.filter(|at| *at <= now + Duration::days(EXPIRY_WARNING_DAYS))
    {
        (
            SsoHealthStatus::NeedsAttention,
            SsoHealthReason::ClientSecretExpiring,
            format!("The client secret expires on {}.", day(at)),
        )
    } else {
        return SsoProviderHealth {
            status: SsoHealthStatus::Active,
            reason: None,
            message: None,
            last_sign_in_at,
            last_failure_at,
        };
    };
    SsoProviderHealth {
        status,
        reason: Some(reason),
        message: Some(message),
        last_sign_in_at,
        last_failure_at,
    }
}

fn failure_message(failure: SignInFailure) -> String {
    match failure {
        SignInFailure::ClientSecretExpired => {
            "The provider reported that the client secret has expired; people can't sign in."
        }
        SignInFailure::ClientCredentialsRejected => {
            "The provider rejected the client ID or secret; people can't sign in."
        }
        SignInFailure::ClientNotAuthorized => {
            "The provider doesn't allow this app to sign people in."
        }
        SignInFailure::RedirectUriMismatch => {
            "The provider's app registration doesn't list this workspace's redirect URL."
        }
        SignInFailure::ProviderUnreachable => "The last sign-in couldn't reach the provider.",
        SignInFailure::ProviderError => "The provider returned an error at the last sign-in.",
        SignInFailure::TokenVerificationFailed => {
            "The provider's sign-in token couldn't be verified at the last sign-in."
        }
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> sso_providers::Model {
        let now = Utc::now();
        sso_providers::Model {
            id: Uuid::new_v4(),
            provider: "keycloak".to_string(),
            name: "Keycloak".to_string(),
            tenant_id: None,
            client_id: "client".to_string(),
            client_secret: "encrypted".to_string(),
            issuer_url: "https://id.example.com/realms/acme".to_string(),
            redirect_url: "https://chat.example.com/auth/keycloak/callback".to_string(),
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

    fn recorded(
        success: Option<i64>,
        failure: Option<(i64, SignInFailure)>,
    ) -> sso_provider_health::Model {
        let ago = |minutes: i64| Utc::now() - Duration::minutes(minutes);
        sso_provider_health::Model {
            provider_id: Uuid::new_v4(),
            last_success_at: success.map(ago),
            last_failure_at: failure.map(|(minutes, _)| ago(minutes)),
            last_failure_reason: failure.map(|(_, failure)| failure.to_string()),
            updated_at: Utc::now(),
        }
    }

    fn health(
        provider: &sso_providers::Model,
        recorded: Option<&sso_provider_health::Model>,
        setup_complete: bool,
        loaded: bool,
    ) -> (SsoHealthStatus, Option<SsoHealthReason>) {
        let health = provider_health(HealthInputs {
            provider,
            recorded,
            setup_complete,
            loaded,
            now: Utc::now(),
        });
        (health.status, health.reason)
    }

    #[test]
    fn health_reports_the_problem_that_stops_sign_in_first() {
        let working = provider();
        assert_eq!(
            health(&working, None, true, true),
            (SsoHealthStatus::Active, None)
        );
        assert_eq!(
            health(&working, None, true, false),
            (
                SsoHealthStatus::Error,
                Some(SsoHealthReason::ProviderUnavailable)
            )
        );
        let disabled = sso_providers::Model {
            is_enabled: false,
            ..provider()
        };
        assert_eq!(
            health(&disabled, None, false, false),
            (
                SsoHealthStatus::NeedsAttention,
                Some(SsoHealthReason::SetupIncomplete)
            )
        );

        let expired = sso_providers::Model {
            client_secret_expires_at: Some(Utc::now() - Duration::days(1)),
            ..provider()
        };
        let fine = recorded(Some(5), None);
        assert_eq!(
            health(&expired, Some(&fine), true, true),
            (
                SsoHealthStatus::Error,
                Some(SsoHealthReason::ClientSecretExpired)
            )
        );
        let expiring = sso_providers::Model {
            client_secret_expires_at: Some(Utc::now() + Duration::days(10)),
            ..provider()
        };
        assert_eq!(
            health(&expiring, None, true, true),
            (
                SsoHealthStatus::NeedsAttention,
                Some(SsoHealthReason::ClientSecretExpiring)
            )
        );
        let later = sso_providers::Model {
            client_secret_expires_at: Some(Utc::now() + Duration::days(90)),
            ..provider()
        };
        assert_eq!(health(&later, None, true, true).0, SsoHealthStatus::Active);
        let proxied = sso_providers::Model {
            use_grengin_proxy: true,
            ..expired.clone()
        };
        assert_eq!(
            health(&proxied, None, true, true).0,
            SsoHealthStatus::Active,
            "the proxy doesn't use the stored secret"
        );
    }

    #[test]
    fn only_a_failure_since_the_last_success_counts() {
        let working = provider();
        let rejected = recorded(
            Some(60),
            Some((5, SignInFailure::ClientCredentialsRejected)),
        );
        assert_eq!(
            health(&working, Some(&rejected), true, true),
            (
                SsoHealthStatus::Error,
                Some(SsoHealthReason::ClientCredentialsRejected)
            )
        );
        let recovered = recorded(Some(1), Some((5, SignInFailure::ClientCredentialsRejected)));
        assert_eq!(
            health(&working, Some(&recovered), true, true).0,
            SsoHealthStatus::Active
        );
        let unreachable = recorded(None, Some((5, SignInFailure::ProviderUnreachable)));
        assert_eq!(
            health(&working, Some(&unreachable), true, true),
            (
                SsoHealthStatus::NeedsAttention,
                Some(SsoHealthReason::ProviderUnreachable)
            )
        );
    }

    #[test]
    fn stored_codes_round_trip() {
        for failure in FAILURES {
            assert_eq!(SignInFailure::try_from(failure.to_string()), Ok(failure));
        }
        assert!(SignInFailure::try_from("retired_code".to_string()).is_err());
    }
}
