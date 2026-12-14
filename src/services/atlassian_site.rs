// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use serde::Deserialize;
use uuid::Uuid;

use crate::{
    auth::{error::AuthError, permissions::PERMISSION_MCP_ADMIN},
    dto::connector_console::AtlassianSite,
    services::{
        authorization::{AuthorizationService, PermissionScopeMode},
        catalog_download::read_body_capped,
        safe_egress::checked_short_call_builder,
    },
    state::SharedState,
};

const MAX_TENANT_INFO_BYTES: usize = 4096;

#[derive(Deserialize)]
struct TenantInfo {
    #[serde(rename = "cloudId")]
    cloud_id: String,
}

// Admins name their Atlassian site instead of finding its cloud ID. Only
// https://<name>.atlassian.net is ever requested, so the input cannot point the server elsewhere.
pub async fn resolve_atlassian_site(
    state: &SharedState,
    actor: Uuid,
    site: &str,
) -> Result<AtlassianSite, AuthError> {
    AuthorizationService::new(&state.database)
        .ensure_permission(
            actor,
            PERMISSION_MCP_ADMIN,
            None,
            PermissionScopeMode::RequireOrgWide,
            None,
        )
        .await?;
    let name = site_name(site).ok_or(AuthError::InvalidRequest { field: "site" })?;
    let host = format!("{name}.atlassian.net");
    let client = checked_short_call_builder()
        .build()
        .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?;
    let response = client
        .get(format!("https://{host}/_edge/tenant_info"))
        .send()
        .await
        .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(AuthError::ResourceNotFound);
    }
    if !response.status().is_success() {
        return Err(AuthError::ServiceTemporarilyUnavailable);
    }
    let body = read_body_capped(response, MAX_TENANT_INFO_BYTES)
        .await
        .map_err(|_| AuthError::ServiceTemporarilyUnavailable)?;
    let cloud_id = serde_json::from_slice::<TenantInfo>(&body)
        .ok()
        .and_then(|info| Uuid::parse_str(&info.cloud_id).ok())
        .ok_or(AuthError::ServiceTemporarilyUnavailable)?;
    Ok(AtlassianSite {
        site: host,
        cloud_id: cloud_id.hyphenated().to_string(),
    })
}

// Accepts `acme`, `acme.atlassian.net` or a pasted site URL; returns the DNS label.
fn site_name(input: &str) -> Option<String> {
    let lower = input.trim().to_ascii_lowercase();
    let without_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let host = without_scheme.split(['/', '?', '#']).next()?;
    let name = host.strip_suffix(".atlassian.net").unwrap_or(host);
    let valid = (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    valid.then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::site_name;

    #[test]
    fn a_site_is_named_by_its_atlassian_net_label_only() {
        for (input, name) in [
            ("grengin", "grengin"),
            (" Grengin ", "grengin"),
            ("grengin.atlassian.net", "grengin"),
            ("https://grengin.atlassian.net/jira/your-work", "grengin"),
            ("http://acme-eu.atlassian.net", "acme-eu"),
        ] {
            assert_eq!(site_name(input).as_deref(), Some(name), "{input}");
        }
        for input in [
            "",
            "grengin.evil.com",
            "evil.com/x.atlassian.net",
            "user@grengin.atlassian.net",
            "grengin.atlassian.net:8080",
            "a.b.atlassian.net",
            "-grengin",
            "grengin-",
            "gr\"engin",
            "169.254.169.254",
            &"a".repeat(64),
        ] {
            assert!(site_name(input).is_none(), "{input}");
        }
    }
}
