// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use openssl::sha::sha256;
use reqwest::{StatusCode, header::LOCATION};

use crate::services::{
    catalog_download::read_body_capped, safe_egress::checked_short_call_builder,
};

const MAX_MODULE_BYTES: usize = 5 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
// jsDelivr builds `+esm` bundles on first request, which can take several seconds.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 3;

pub struct FetchedModule {
    pub source: String,
    pub sha256: String,
    pub bytes: usize,
    pub cached: bool,
}

/// Modules are cached by URL. The model's imports pin exact versions, so a cached entry never
/// goes stale; transitive imports keep whatever the CDN served first.
pub fn cache_dir(file_storage_root: &Path) -> PathBuf {
    file_storage_root.join(".js-cache")
}

fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = checked_short_call_builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .map_err(|e| format!("package client unavailable: {e}"))?;
    Ok(CLIENT.get_or_init(|| client))
}

pub async fn fetch(url: &str, cache_dir: &Path) -> Result<FetchedModule, String> {
    let path = cache_dir.join(format!("{}.js", hex(&sha256(url.as_bytes()))));
    if let Ok(bytes) = tokio::fs::read(&path).await {
        return module(bytes, true);
    }
    let bytes = download(url).await?;
    let fetched = module(bytes, false)?;
    // The cache is best effort: a failed or skipped write only means the next run downloads again.
    if tokio::fs::create_dir_all(cache_dir).await.is_ok()
        && cache_has_room(cache_dir, fetched.source.len()).await
    {
        let partial = path.with_extension(format!("{}.part", uuid::Uuid::new_v4()));
        let written = tokio::fs::write(&partial, fetched.source.as_bytes())
            .await
            .is_ok()
            && tokio::fs::rename(&partial, &path).await.is_ok();
        if !written {
            let _ = tokio::fs::remove_file(&partial).await;
        }
    }
    Ok(fetched)
}

// The model picks the packages, so the cache stops growing at a fixed size instead of filling the
// disk; past it, modules are downloaded for each run.
async fn cache_has_room(cache_dir: &Path, adding: usize) -> bool {
    let Ok(mut entries) = tokio::fs::read_dir(cache_dir).await else {
        return false;
    };
    let mut used = 0u64;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Ok(meta) = entry.metadata().await {
            used += meta.len();
        }
    }
    used + adding as u64 <= MAX_CACHE_BYTES
}

/// Follows redirects only within the allowed CDNs, re-checking each hop.
async fn download(url: &str) -> Result<Vec<u8>, String> {
    let client = client()?;
    let mut current = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let response = client
            .get(&current)
            .send()
            .await
            .map_err(|e| format!("fetching {current} failed: {}", e.without_url()))?;
        let status = response.status();
        if status.is_redirection() {
            let next = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|location| response.url().join(location).ok())
                .ok_or_else(|| format!("{current} redirected without a location"))?;
            js_sandbox::resolve::check_url(next.as_str(), &current)?;
            current = next.into();
            continue;
        }
        if status != StatusCode::OK {
            return Err(format!("{current} returned HTTP {}", status.as_u16()));
        }
        return read_body_capped(response, MAX_MODULE_BYTES)
            .await
            .map_err(|e| e.to_string());
    }
    Err(format!("{url} redirected more than {MAX_REDIRECTS} times"))
}

fn module(bytes: Vec<u8>, cached: bool) -> Result<FetchedModule, String> {
    let sha256 = hex(&sha256(&bytes));
    let len = bytes.len();
    let source =
        String::from_utf8(bytes).map_err(|_| "the module is not UTF-8 text".to_string())?;
    Ok(FetchedModule {
        source,
        sha256,
        bytes: len,
        cached,
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_record_their_digest_and_must_be_text() {
        let fetched = module(b"export default 1;".to_vec(), false).unwrap();
        assert_eq!(fetched.bytes, 17);
        assert_eq!(fetched.sha256.len(), 64);
        assert!(module(vec![0xff, 0xfe], false).is_err());
    }

    #[tokio::test]
    async fn cached_modules_are_served_without_the_network() {
        let dir = std::env::temp_dir().join(format!("js-cache-test-{}", uuid::Uuid::new_v4()));
        let url = "https://cdn.jsdelivr.net/npm/demo@1.0.0/+esm";
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join(format!("{}.js", hex(&sha256(url.as_bytes()))));
        tokio::fs::write(&path, "export const x = 1;")
            .await
            .unwrap();
        let fetched = fetch(url, &dir).await.unwrap();
        assert!(fetched.cached);
        assert_eq!(fetched.source, "export const x = 1;");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
