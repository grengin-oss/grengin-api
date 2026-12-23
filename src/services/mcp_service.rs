// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::error::AuthError,
    error::AppError,
    models::mcp_servers,
    services::{connector_sign_ins::SignIns, visible_departments::VisibleDepartments},
    state::SharedState,
};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

pub async fn resolve_server_connected(
    state: &SharedState,
    server: &mcp_servers::Model,
    visible: &VisibleDepartments,
) -> Result<bool, AuthError> {
    let sign_ins = SignIns::load(
        &state.database,
        std::slice::from_ref(server),
        visible,
        Utc::now(),
    )
    .await?;
    Ok(sign_ins.connected(server))
}

pub fn build_oauth_callback_response(
    redirect_uri: Option<&str>,
    server_id: Uuid,
    success: bool,
) -> Response {
    if let Some(redirect_uri) = redirect_uri {
        let separator = if redirect_uri.contains('?') { "&" } else { "?" };
        let status_value = if success { "success" } else { "error" };
        let url =
            format!("{redirect_uri}{separator}mcp_server_id={server_id}&status={status_value}");
        return Redirect::to(&url).into_response();
    }

    let body = json!({
        "success": success,
        "server_id": server_id,
        "status": if success { "success" } else { "error" }
    });
    (StatusCode::OK, Json(body)).into_response()
}

pub fn map_mcp_access_error(err: AppError) -> AuthError {
    match err {
        AppError::DbTimeout => AuthError::DbTimeout,
        AppError::DbUnavailable => AuthError::DbUnavailable,
        AppError::ResourceNotFound => AuthError::ResourceNotFound,
        _ => AuthError::ServiceTemporarilyUnavailable,
    }
}
