// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    handlers::oidc::{
        apple_oauth_callback_form, azure_mobile_oauth_callback_get,
        azure_mobile_oauth_callback_post, list_auth_providers, oidc_login_start,
        oidc_oauth_callback_get, oidc_oauth_callback_post,
    },
    state::SharedState,
};
use axum::{Router, extract::DefaultBodyLimit, routing::get};

// These routes read a body before anyone has signed in; codes and tokens are a few KB.
pub const SIGN_IN_BODY_BYTES: usize = 64 * 1024;

pub fn oidc_routes() -> Router<SharedState> {
    Router::new()
        .route("/auth/providers", get(list_auth_providers))
        .route("/auth/{provider}", get(oidc_login_start))
        .route(
            "/auth/apple/callback",
            axum::routing::post(apple_oauth_callback_form).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/auth/{provider}/callback",
            get(oidc_oauth_callback_get)
                .post(oidc_oauth_callback_post)
                .layer(DefaultBodyLimit::max(SIGN_IN_BODY_BYTES)),
        )
        .route(
            "/auth/azure/mobile/callback",
            get(azure_mobile_oauth_callback_get)
                .post(azure_mobile_oauth_callback_post)
                .layer(DefaultBodyLimit::max(SIGN_IN_BODY_BYTES)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        routes::auth::auth_routes, services::department_helpers::tests::security_test_settings,
        state::AppState,
    };

    #[test]
    fn apple_form_callback_coexists_with_dynamic_oidc_callback() {
        let _ = oidc_routes();
    }

    #[tokio::test]
    async fn sign_in_routes_refuse_an_upload_sized_body() {
        let state = AppState::for_tests(
            sea_orm::DatabaseConnection::default(),
            security_test_settings("postgres://unused".into()),
        );
        let app = oidc_routes()
            .merge(auth_routes())
            .layer(DefaultBodyLimit::max(50 * 1024 * 1024))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::new();
        for path in [
            "/auth/refresh",
            "/auth/google/callback",
            "/auth/azure/mobile/callback",
        ] {
            // An empty object lacks the required fields, so no request gets as far as the database.
            for (padding, status) in [(0, 422), (SIGN_IN_BODY_BYTES, 413)] {
                let response = client
                    .post(format!("http://{address}{path}"))
                    .header("content-type", "application/json")
                    .body(format!("{{}}{}", " ".repeat(padding)))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    status,
                    "{path} with {padding} spare bytes"
                );
            }
        }
    }
}
