// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use axum::{Router, routing::get};

use crate::{
    handlers::swagger_ui::{openapi_json, swagger_ui_asset, swagger_ui_index, swagger_ui_redirect},
    state::SharedState,
};

pub fn swagger_ui_routes() -> Router<SharedState> {
    Router::new()
        .route("/swagger-ui", get(swagger_ui_redirect))
        .route("/swagger-ui/", get(swagger_ui_index))
        .route("/swagger-ui/{*file}", get(swagger_ui_asset))
        .route("/openapi.json", get(openapi_json))
}
