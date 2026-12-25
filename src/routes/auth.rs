// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    handlers::auth::handle_refresh_token, routes::oidc::SIGN_IN_BODY_BYTES, state::SharedState,
};
use axum::{Router, extract::DefaultBodyLimit, routing::post};

pub fn auth_routes() -> Router<SharedState> {
    Router::new().route(
        "/auth/refresh",
        post(handle_refresh_token).layer(DefaultBodyLimit::max(SIGN_IN_BODY_BYTES)),
    )
}
