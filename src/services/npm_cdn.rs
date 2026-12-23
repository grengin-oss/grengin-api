// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};

use openssl::sha::sha256;
use reqwest::{StatusCode, header::LOCATION};

use crate::services::{catalog_download::read_body_capped, safe_egress::public_short_call_builder};

const MAX_MODULE_BYTES: usize = 5 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CACHE_FILES: usize = 2_000;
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
    let client = public_short_call_builder()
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
    // The cache is best effort: a failed write only means the next run downloads again. One
    // blocking task, so a run that is stopped here can't leave half a file behind.
    let (dir, source) = (cache_dir.to_path_buf(), fetched.source.clone());
    let _ = tokio::task::spawn_blocking(move || {
        store(&dir, &path, &source, MAX_CACHE_BYTES, MAX_CACHE_FILES)
    })
    .await;
    Ok(fetched)
}

fn store(
    dir: &Path,
    path: &Path,
    source: &str,
    max_bytes: u64,
    max_files: usize,
) -> std::io::Result<()> {
    // Making room and writing are one step, or runs that store together each see room for themselves.
    static STORING: Mutex<()> = Mutex::new(());
    let _storing = STORING.lock().unwrap_or_else(PoisonError::into_inner);
    std::fs::create_dir_all(dir)?;
    make_room(dir, source.len() as u64, max_bytes, max_files)?;
    let partial = path.with_extension(format!("{}.part", uuid::Uuid::new_v4()));
    let written = std::fs::write(&partial, source).and_then(|()| std::fs::rename(&partial, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written
}

// The model picks the packages, so the cache has a fixed size: the oldest files make way.
fn make_room(dir: &Path, adding: u64, max_bytes: u64, max_files: usize) -> std::io::Result<()> {
    let mut files: Vec<_> = std::fs::read_dir(dir)?
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .collect();
    files.sort();
    let mut used = files.iter().map(|(_, len, _)| len).sum::<u64>() + adding;
    let mut count = files.len() + 1;
    for (_, len, path) in files {
        if used <= max_bytes && count <= max_files {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            used -= len;
            count -= 1;
        }
    }
    Ok(())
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

    #[test]
    fn a_full_cache_drops_its_oldest_files() {
        let dir = std::env::temp_dir().join(format!("js-cache-test-{}", uuid::Uuid::new_v4()));
        let kept = |max_bytes, max_files| {
            for name in ["a.js", "b.js", "c.js"] {
                store(&dir, &dir.join(name), "1234", max_bytes, max_files).unwrap();
                std::thread::sleep(Duration::from_millis(15));
            }
            let mut names: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            std::fs::remove_dir_all(&dir).unwrap();
            names
        };
        assert_eq!(kept(100, 100), ["a.js", "b.js", "c.js"]);
        assert_eq!(kept(8, 100), ["b.js", "c.js"]);
        assert_eq!(kept(100, 1), ["c.js"]);
    }

    #[test]
    fn stores_that_overlap_stay_within_the_cache_limit() {
        let dir = std::env::temp_dir().join(format!("js-cache-test-{}", uuid::Uuid::new_v4()));
        let source = "x".repeat(1024 * 1024);
        let start = std::sync::Barrier::new(16);
        std::thread::scope(|scope| {
            for index in 0..16 {
                let (dir, source, start) = (&dir, &source, &start);
                scope.spawn(move || {
                    start.wait();
                    store(dir, &dir.join(format!("{index}.js")), source, 3 << 20, 100).unwrap();
                });
            }
        });
        let kept = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(kept, 3);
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
