// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use url::Url;

/// Module name of the code the model wrote; its imports are the "direct" ones.
pub const MAIN_MODULE: &str = "grengin:main";

const JSDELIVR: &str = "cdn.jsdelivr.net";
const UNPKG: &str = "unpkg.com";
const ESM_SH: &str = "esm.sh";
const MAX_URL_BYTES: usize = 2048;

pub const IMPORT_HELP: &str = "Import packages as npm:<name>@<exact version> \
(for example `import { Document } from \"npm:docx@9.16.2\"`), or as a full https URL with an \
exact version on cdn.jsdelivr.net/npm/, unpkg.com or esm.sh.";

/// Turns an import specifier into the absolute URL to load. Pure, so the child and the
/// parent agree on it.
pub fn resolve_specifier(base: &str, name: &str) -> Result<String, String> {
    if let Some(spec) = name.strip_prefix("npm:") {
        let (package, version, subpath) = split_package(spec)
            .ok_or_else(|| format!("`{name}` has no exact version. {IMPORT_HELP}"))?;
        let path = if subpath.is_empty() {
            String::new()
        } else {
            format!("/{subpath}")
        };
        return Ok(format!(
            "https://{JSDELIVR}/npm/{package}@{version}{path}/+esm"
        ));
    }
    if name.starts_with("https://") || name.starts_with("http://") {
        return Url::parse(name)
            .map(canonical)
            .map_err(|_| format!("`{name}` is not a valid URL"));
    }
    if name.starts_with('/') || name.starts_with("./") || name.starts_with("../") {
        let base = Url::parse(base).map_err(|_| {
            format!("`{name}` is a relative import outside a package. {IMPORT_HELP}")
        })?;
        return base
            .join(name)
            .map(canonical)
            .map_err(|_| format!("`{name}` can't be resolved against {base}"));
    }
    Err(format!("`{name}` can't be imported. {IMPORT_HELP}"))
}

// The server never sees a fragment, and jsDelivr's files don't depend on the query. Without them,
// one module has one URL, so it is loaded and cached once.
fn canonical(mut url: Url) -> String {
    url.set_fragment(None);
    if url.host_str() == Some(JSDELIVR) {
        url.set_query(None);
    }
    url.to_string()
}

/// Decides whether a resolved URL may be loaded. The model's own imports must pin an exact
/// version on an allowed CDN. A CDN module's imports must stay on that CDN; their versions are
/// whatever the pinned module asked for.
pub fn check_url(url: &str, importer: &str) -> Result<(), String> {
    if url.len() > MAX_URL_BYTES {
        return Err(format!(
            "a package URL may be at most {MAX_URL_BYTES} bytes"
        ));
    }
    let parsed = Url::parse(url).map_err(|_| format!("`{url}` is not a valid URL"))?;
    if parsed.scheme() != "https" {
        return Err(format!("`{url}` must use https. {IMPORT_HELP}"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return Err(format!("`{url}` must not carry credentials or a port"));
    }
    if parsed.as_str() != canonical(parsed.clone()) {
        return Err(format!(
            "`{url}` must not carry a fragment or an unused query"
        ));
    }
    let host = parsed.host_str().unwrap_or_default();
    if ![JSDELIVR, UNPKG, ESM_SH].contains(&host) {
        return Err(format!(
            "`{host}` is not an allowed package host. {IMPORT_HELP}"
        ));
    }
    let path = parsed.path();
    if host == JSDELIVR && !path.starts_with("/npm/") {
        return Err(format!(
            "only cdn.jsdelivr.net/npm/ is allowed, not `{path}`"
        ));
    }
    if importer == MAIN_MODULE {
        let spec = if host == JSDELIVR {
            &path["/npm/".len()..]
        } else {
            path.trim_start_matches('/')
        };
        if split_package(spec).is_none() {
            return Err(format!(
                "`{url}` has no exact package version. {IMPORT_HELP}"
            ));
        }
        return Ok(());
    }
    let importer_host = Url::parse(importer)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned));
    if importer_host.as_deref() != Some(host) {
        return Err(format!(
            "a module from {importer} may only import from its own host, not `{host}`"
        ));
    }
    Ok(())
}

/// Splits `name@1.2.3/sub/path` or `@scope/name@1.2.3/sub/path`; the version must be exact.
fn split_package(spec: &str) -> Option<(&str, &str, &str)> {
    let name_end = if spec.starts_with('@') {
        let slash = spec.find('/')?;
        slash + 1 + spec[slash + 1..].find('@')?
    } else {
        spec.find('@')?
    };
    let package = &spec[..name_end];
    let rest = &spec[name_end + 1..];
    let (version, subpath) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let version = version.split(['?', '#']).next().unwrap_or_default();
    (valid_package_name(package) && exact_version(version)).then_some((package, version, subpath))
}

fn valid_package_name(name: &str) -> bool {
    let bare = name.strip_prefix('@').unwrap_or(name);
    !bare.is_empty()
        && bare.split('/').count() == usize::from(name.starts_with('@')) + 1
        && bare
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-._/".contains(c))
}

fn exact_version(version: &str) -> bool {
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        && pre.is_none_or(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_shorthand_maps_to_jsdelivr_esm() {
        assert_eq!(
            resolve_specifier(MAIN_MODULE, "npm:docx@9.16.2").unwrap(),
            "https://cdn.jsdelivr.net/npm/docx@9.16.2/+esm"
        );
        assert_eq!(
            resolve_specifier(MAIN_MODULE, "npm:@pdf-lib/upng@1.0.1").unwrap(),
            "https://cdn.jsdelivr.net/npm/@pdf-lib/upng@1.0.1/+esm"
        );
        assert_eq!(
            resolve_specifier(MAIN_MODULE, "npm:flint-chart@1.2.1/dist/core/index.js").unwrap(),
            "https://cdn.jsdelivr.net/npm/flint-chart@1.2.1/dist/core/index.js/+esm"
        );
    }

    #[test]
    fn imports_without_an_exact_version_are_refused() {
        for name in [
            "npm:docx",
            "npm:docx@^9.0.0",
            "npm:docx@latest",
            "npm:docx@9",
            "docx",
            "./local.js",
        ] {
            assert!(resolve_specifier(MAIN_MODULE, name).is_err(), "{name}");
        }
        for url in [
            "https://cdn.jsdelivr.net/npm/docx/+esm",
            "https://cdn.jsdelivr.net/npm/docx@9/+esm",
            "https://unpkg.com/docx@latest/build/index.mjs",
            "https://esm.sh/docx",
        ] {
            assert!(check_url(url, MAIN_MODULE).is_err(), "{url}");
        }
    }

    #[test]
    fn only_allowed_https_hosts_load() {
        for url in [
            "http://cdn.jsdelivr.net/npm/docx@9.16.2/+esm",
            "https://evil.example/npm/docx@9.16.2/+esm",
            "https://cdn.jsdelivr.net/gh/user/repo@1.0.0/x.js",
            "https://user:pw@esm.sh/docx@9.16.2",
            "https://esm.sh:8443/docx@9.16.2",
            "https://169.254.169.254/latest/meta-data",
        ] {
            assert!(check_url(url, MAIN_MODULE).is_err(), "{url}");
        }
        for url in [
            "https://cdn.jsdelivr.net/npm/docx@9.16.2/+esm",
            "https://unpkg.com/pdf-lib@1.17.1/dist/pdf-lib.esm.js",
            "https://esm.sh/docx@9.16.2?bundle&target=es2022",
            "https://esm.sh/@scope/pkg@1.0.0-beta.1/sub",
        ] {
            assert!(check_url(url, MAIN_MODULE).is_ok(), "{url}");
        }
    }

    #[test]
    fn one_module_has_one_url() {
        for name in [
            "https://cdn.jsdelivr.net/npm/docx@9.16.2/+esm#1",
            "https://cdn.jsdelivr.net/npm/docx@9.16.2/+esm?copy=2#3",
        ] {
            assert_eq!(
                resolve_specifier(MAIN_MODULE, name).unwrap(),
                "https://cdn.jsdelivr.net/npm/docx@9.16.2/+esm"
            );
            assert!(check_url(name, MAIN_MODULE).is_err());
        }
        assert_eq!(
            resolve_specifier(MAIN_MODULE, "https://esm.sh/docx@9.16.2?bundle#x").unwrap(),
            "https://esm.sh/docx@9.16.2?bundle"
        );
    }

    #[test]
    fn cdn_modules_resolve_their_imports_on_the_same_host() {
        let base = "https://cdn.jsdelivr.net/npm/pdf-lib@1.17.1/+esm";
        let dep = resolve_specifier(base, "/npm/pako@1.0.11/+esm").unwrap();
        assert_eq!(dep, "https://cdn.jsdelivr.net/npm/pako@1.0.11/+esm");
        assert!(check_url(&dep, base).is_ok());
        let esm = "https://esm.sh/docx@9.16.2?bundle";
        let inner = resolve_specifier(esm, "/docx@9.16.2/es2022/docx.bundle.mjs").unwrap();
        assert!(check_url(&inner, esm).is_ok());
        assert!(check_url("https://unpkg.com/x@1.0.0/x.js", base).is_err());
        assert!(check_url("https://cdn.jsdelivr.net/gh/a/b/x.js", base).is_err());
    }
}
