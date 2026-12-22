// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::sync::OnceLock;

use axum::{
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use utoipa::OpenApi;

use crate::docs::openapis::ApiDoc;

// The branded docs page and the Swagger UI files it loads, embedded so the page works offline.
// Upstream files and their provenance: swagger-ui-dist/README.md.
const DOCS_ASSETS: [(&str, &str, &[u8]); 7] = [
    (
        "index.html",
        "text/html",
        include_bytes!("../../swagger-overrides/index.html"),
    ),
    (
        "custom.css",
        "text/css",
        include_bytes!("../../swagger-overrides/custom.css"),
    ),
    (
        "grengin-icon.ico",
        "image/x-icon",
        include_bytes!("../../swagger-overrides/grengin-icon.ico"),
    ),
    (
        "grengin-logo.svg",
        "image/svg+xml",
        include_bytes!("../../swagger-overrides/grengin-logo.svg"),
    ),
    (
        "swagger-ui.css",
        "text/css",
        include_bytes!("../../swagger-ui-dist/swagger-ui.css"),
    ),
    (
        "swagger-ui-bundle.js",
        "text/javascript",
        include_bytes!("../../swagger-ui-dist/swagger-ui-bundle.js"),
    ),
    (
        "swagger-ui-standalone-preset.js",
        "text/javascript",
        include_bytes!("../../swagger-ui-dist/swagger-ui-standalone-preset.js"),
    ),
];

fn docs_asset(name: &str) -> Option<(&'static str, &'static [u8])> {
    DOCS_ASSETS
        .iter()
        .find(|(file, _, _)| *file == name)
        .map(|(_, content_type, bytes)| (*content_type, *bytes))
}

pub fn docs_asset_response(name: &str) -> Response {
    match docs_asset(name) {
        Some((content_type, bytes)) => {
            (StatusCode::OK, [(CONTENT_TYPE, content_type)], bytes).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn openapi_document() -> &'static str {
    static DOCUMENT: OnceLock<String> = OnceLock::new();
    DOCUMENT.get_or_init(|| serde_json::to_string(&ApiDoc::openapi()).unwrap_or_default())
}

pub fn openapi_response() -> Response {
    (
        StatusCode::OK,
        [(CONTENT_TYPE, "application/json")],
        openapi_document(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_docs_page_and_every_file_it_loads_are_served() {
        let (content_type, index) = docs_asset("index.html").unwrap();
        assert_eq!(content_type, "text/html");
        let page = std::str::from_utf8(index).unwrap();
        for file in [
            "grengin-icon.ico",
            "swagger-ui.css",
            "custom.css",
            "swagger-ui-bundle.js",
            "swagger-ui-standalone-preset.js",
        ] {
            assert!(page.contains(&format!("./{file}")), "{file}");
            assert!(!docs_asset(file).unwrap().1.is_empty(), "{file}");
        }
        assert!(page.contains(r#"url: "../openapi.json""#));
        assert_eq!(
            docs_asset("swagger-ui-bundle.js").unwrap().0,
            "text/javascript"
        );
        for missing in ["", "swagger-initializer.js", "../Cargo.toml", "index.html/"] {
            assert!(docs_asset(missing).is_none(), "{missing}");
            assert_eq!(docs_asset_response(missing).status(), StatusCode::NOT_FOUND);
        }
    }

    #[test]
    fn the_openapi_document_is_valid_json() {
        let document: serde_json::Value = serde_json::from_str(openapi_document()).unwrap();
        assert!(document["openapi"].as_str().unwrap().starts_with("3."));
        assert!(
            document["paths"]
                .as_object()
                .is_some_and(|paths| !paths.is_empty())
        );
        assert_eq!(document["servers"][0]["url"], "./");
        assert_eq!(openapi_response().status(), StatusCode::OK);
    }
}
