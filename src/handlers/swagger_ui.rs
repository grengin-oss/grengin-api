// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use axum::{
    extract::Path,
    response::{Redirect, Response},
};

use crate::services::swagger_ui::{docs_asset_response, openapi_response};

pub async fn swagger_ui_redirect() -> Redirect {
    Redirect::to("/swagger-ui/")
}

pub async fn swagger_ui_index() -> Response {
    docs_asset_response("index.html")
}

pub async fn swagger_ui_asset(Path(file): Path<String>) -> Response {
    docs_asset_response(&file)
}

pub async fn openapi_json() -> Response {
    openapi_response()
}
