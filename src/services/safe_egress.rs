// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
};

use crate::{error::AppError, services::http_client::HttpTimeouts};

// Remote MCP servers and OAuth token endpoints are admin-supplied. Their URLs are checked as text when
// saved, but a host name can still resolve to cloud metadata or a link-local address, so every address
// is checked again at connect time. Private networks stay allowed, since on-premise MCP servers are
// expected, except for a connector plugin that is set to stay off them.
pub(super) enum DestinationError {
    Lookup,
    Unsafe,
}

pub(super) async fn resolve_destination(
    host: &str,
    allow_private: bool,
) -> Result<Vec<SocketAddr>, DestinationError> {
    let addresses: Vec<_> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|_| DestinationError::Lookup)?
        .collect();
    if addresses.is_empty() {
        return Err(DestinationError::Lookup);
    }
    for address in &addresses {
        connector_plugin::validate_destination_ip(address.ip(), allow_private)
            .map_err(|_| DestinationError::Unsafe)?;
    }
    Ok(addresses)
}

async fn resolve_checked(host: &str, allow_private: bool) -> std::io::Result<Vec<SocketAddr>> {
    resolve_destination(host, allow_private)
        .await
        .map_err(|_| std::io::Error::other("destination lookup refused"))
}

struct CheckedResolver {
    allow_private: bool,
}

impl reqwest::dns::Resolve for CheckedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let addresses = resolve_checked(name.as_str(), allow_private).await?;
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

struct CheckedMcpResolver;

impl reqwest_mcp::dns::Resolve for CheckedMcpResolver {
    fn resolve(&self, name: reqwest_mcp::dns::Name) -> reqwest_mcp::dns::Resolving {
        Box::pin(async move {
            let addresses = resolve_checked(name.as_str(), true).await?;
            Ok(Box::new(addresses.into_iter()) as reqwest_mcp::dns::Addrs)
        })
    }
}

// A proxy would resolve the name itself and bypass the check, and a redirect could leave the vetted host.
pub fn mcp_client_builder() -> reqwest_mcp::ClientBuilder {
    reqwest_mcp::Client::builder()
        .no_proxy()
        .redirect(reqwest_mcp::redirect::Policy::none())
        .dns_resolver(Arc::new(CheckedMcpResolver))
}

pub fn checked_short_call_builder() -> reqwest::ClientBuilder {
    checked_sso_call_builder().no_proxy()
}

pub fn checked_sso_call_builder() -> reqwest::ClientBuilder {
    checked_call_builder(true)
}

fn checked_call_builder(allow_private: bool) -> reqwest::ClientBuilder {
    HttpTimeouts::SHORT_CALL.apply(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(CheckedResolver { allow_private })),
    )
}

// The client for a server's own OAuth endpoints. reqwest never asks the resolver about a literal IP
// address, so those are checked here, before anything is sent.
pub fn oauth_token_client<'a>(
    endpoints: impl IntoIterator<Item = &'a str>,
    allow_private: bool,
) -> Result<&'static reqwest::Client, AppError> {
    static ANY_NETWORK: OnceLock<reqwest::Client> = OnceLock::new();
    static PUBLIC_ONLY: OnceLock<reqwest::Client> = OnceLock::new();
    if !endpoints
        .into_iter()
        .all(|endpoint| literal_address_allowed(endpoint, allow_private))
    {
        eprintln!("OAuth token endpoint refused: its address is not allowed");
        return Err(AppError::ServiceTemporarilyUnavailable);
    }
    let client = if allow_private {
        &ANY_NETWORK
    } else {
        &PUBLIC_ONLY
    };
    Ok(client.get_or_init(|| {
        checked_call_builder(allow_private)
            .no_proxy()
            .build()
            .expect("the OAuth token client uses only static settings")
    }))
}

fn literal_address_allowed(endpoint: &str, allow_private: bool) -> bool {
    let Ok(endpoint) = url::Url::parse(endpoint) else {
        return false;
    };
    let address: IpAddr = match endpoint.host() {
        Some(url::Host::Ipv4(ip)) => ip.into(),
        Some(url::Host::Ipv6(ip)) => ip.into(),
        Some(url::Host::Domain(_)) => return true,
        None => return false,
    };
    connector_plugin::validate_destination_ip(address, allow_private).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn names_resolving_to_metadata_or_link_local_are_refused() {
        for host in ["169.254.169.254", "fe80::1", "fd00:ec2::254"] {
            assert!(resolve_checked(host, true).await.is_err(), "{host}");
        }
    }

    #[tokio::test]
    async fn private_and_loopback_destinations_stay_allowed() {
        for host in ["127.0.0.1", "10.1.2.3", "192.168.1.10", "localhost"] {
            assert!(resolve_checked(host, true).await.is_ok(), "{host}");
            assert!(resolve_checked(host, false).await.is_err(), "{host}");
        }
    }

    #[tokio::test]
    async fn token_endpoints_follow_the_private_network_setting() {
        for (endpoint, with_private, without_private) in [
            ("https://8.8.8.8/token", true, true),
            ("https://login.example.com/token", true, true),
            ("http://127.0.0.1:9/token", true, false),
            ("https://10.1.2.3/token", true, false),
            ("https://[fd12::1]/token", true, false),
            ("https://169.254.169.254/token", false, false),
            ("not a url", false, false),
        ] {
            for (allow_private, expected) in [(true, with_private), (false, without_private)] {
                assert_eq!(
                    oauth_token_client([endpoint], allow_private).is_ok(),
                    expected,
                    "{endpoint} {allow_private}"
                );
            }
        }
        assert!(
            oauth_token_client(["https://8.8.8.8/token", "https://10.1.2.3/refresh"], false)
                .is_err()
        );
        let public_only = oauth_token_client(["http://localhost:9/token"], false).unwrap();
        let refused = public_only
            .post("http://localhost:9/token")
            .send()
            .await
            .unwrap_err();
        assert!(format!("{refused:?}").contains("destination lookup refused"));
    }
}
