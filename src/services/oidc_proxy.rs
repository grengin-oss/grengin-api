// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::{error::AuthError, sso_proxy::sso_proxy_jwks_url},
    dto::oauth::AuthProvider,
    models::users::MicrosoftIds,
    state::SharedState,
};
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header,
    jwk::{Jwk, JwkSet},
};
use serde::Deserialize;

#[allow(dead_code)]
#[derive(Deserialize)]
pub struct ProxyAssertionClaims {
    pub aud: String,
    pub email: Option<String>,
    #[serde(default)]
    pub email_verified: Option<bool>,
    pub exp: u64,
    pub iat: u64,
    pub iss: String,
    pub name: Option<String>,
    pub nonce: Option<String>,
    pub picture: Option<String>,
    pub provider: String,
    pub provider_sub: Option<String>,
    // Microsoft only: the token's `tid` and `oid`. Older proxies omit them, and any JSON type is
    // accepted so a malformed value drops the IDs instead of the sign-in.
    #[serde(default)]
    pub provider_tenant_id: Option<serde_json::Value>,
    #[serde(default)]
    pub provider_object_id: Option<serde_json::Value>,
}

impl ProxyAssertionClaims {
    /// The Microsoft IDs the proxy read from its validated token. Only call this on claims that
    /// [`verify_proxy_assertion`] returned.
    pub fn microsoft_ids(&self) -> Option<MicrosoftIds> {
        if !self.provider.eq_ignore_ascii_case("azure") {
            return None;
        }
        MicrosoftIds::new(
            self.provider_tenant_id.as_ref()?.as_str()?,
            self.provider_object_id.as_ref()?.as_str()?,
        )
    }
}

pub async fn provider_uses_proxy(app_state: &SharedState, provider: &AuthProvider) -> bool {
    app_state
        .oidc_provider(provider)
        .await
        .map(|runtime| runtime.use_grengin_proxy)
        .unwrap_or(false)
}

fn select_assertion_jwk<'a>(jwks: &'a JwkSet, kid: Option<&str>) -> Option<&'a Jwk> {
    if let Some(kid) = kid {
        if let Some(found) = jwks.find(kid) {
            return Some(found);
        }
    }
    jwks.keys
        .iter()
        .find(|key| key.common.key_id.is_some())
        .or_else(|| jwks.keys.first())
}

pub async fn verify_proxy_assertion(
    app_state: &SharedState,
    provider: &AuthProvider,
    assertion: &str,
    expected_nonce: &str,
    expected_audience: &str,
) -> Result<ProxyAssertionClaims, AuthError> {
    let header = decode_header(assertion).map_err(|e| {
        eprintln!("proxy assertion header decode error: {e:?}");
        AuthError::InvalidToken
    })?;
    if header.alg != Algorithm::EdDSA {
        return Err(AuthError::InvalidToken);
    }

    let jwks_url = sso_proxy_jwks_url();
    let sso_client = &app_state.sso_client;
    let response = sso_client
        .send(sso_client.get(jwks_url))
        .await
        .map_err(|e| {
            eprintln!("proxy jwks fetch error: {e:?}");
            AuthError::ServiceTemporarilyUnavailable
        })?;
    if !response.status.is_success() {
        eprintln!("proxy jwks http error: {}", response.status);
        return Err(AuthError::ServiceTemporarilyUnavailable);
    }
    let jwks = response.json::<JwkSet>().map_err(|e| {
        eprintln!("proxy jwks parse error: {e:?}");
        AuthError::ServiceTemporarilyUnavailable
    })?;
    let jwk = select_assertion_jwk(&jwks, header.kid.as_deref()).ok_or_else(|| {
        eprintln!("proxy jwks key selection failed for kid={:?}", header.kid);
        AuthError::InvalidToken
    })?;
    let key = DecodingKey::from_jwk(jwk).map_err(|e| {
        eprintln!("proxy jwk decoding key error: {e:?}");
        AuthError::InvalidToken
    })?;

    let mut validation = Validation::new(Algorithm::EdDSA);
    validation.set_required_spec_claims(&["exp", "aud", "iss", "sub"]);
    validation.set_audience(&[expected_audience]);
    let expected_issuer = crate::auth::sso_proxy::sso_proxy_url();
    validation.set_issuer(&[&expected_issuer]);

    let token = decode::<ProxyAssertionClaims>(assertion, &key, &validation).map_err(|e| {
        eprintln!("proxy assertion validation error: {e:?}");
        AuthError::InvalidToken
    })?;
    let claims = token.claims;

    if !claims.provider.eq_ignore_ascii_case(provider) {
        return Err(AuthError::InvalidToken);
    }
    if claims.nonce.as_deref() != Some(expected_nonce) {
        return Err(AuthError::InvalidToken);
    }

    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_malformed_microsoft_ids_keep_the_assertion_usable() {
        let tenant = "11111111-2222-4333-8444-555555555555";
        let object = "66666666-7777-4888-8999-aaaaaaaaaaaa";
        let claims = |provider: &str, tenant_id: serde_json::Value| -> ProxyAssertionClaims {
            serde_json::from_value(serde_json::json!({
                "aud": "https://chat.example.com", "exp": 4_102_444_800_u64,
                "iat": 1_700_000_000_u64, "iss": "https://sso.example.com",
                "provider": provider, "provider_sub": "proxy-subject",
                "provider_tenant_id": tenant_id, "provider_object_id": object
            }))
            .expect("assertion claims")
        };
        assert_eq!(
            claims("azure", tenant.into()).microsoft_ids(),
            MicrosoftIds::new(tenant, object)
        );
        assert_eq!(claims("google", tenant.into()).microsoft_ids(), None);
        for malformed in [
            serde_json::json!(null),
            serde_json::json!(7),
            tenant.replace('-', "").into(),
        ] {
            assert_eq!(claims("azure", malformed).microsoft_ids(), None);
        }
    }
}
