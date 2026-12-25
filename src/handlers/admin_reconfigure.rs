// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use axum::{Json, extract::State, http::HeaderMap};
use reqwest::StatusCode;

use crate::{
    auth::{
        claims::Claims,
        error::{AuthError, Error},
    },
    dto::admin_reconfigure_dto::{
        BinariesUpdateRequest, BinariesUpdateResponse, DomainReconfigureRequest,
        DomainReconfigureResponse, ReconfigureAvailableResponse,
    },
    services::reconfigure::{
        self, BinaryUpdatePlan, build_script_availability, ensure_system_maintainer,
    },
    state::SharedState,
};

#[utoipa::path(
    get,
    path = "/admin/reconfigure/available",
    summary = "Check which reconfigure scripts are available",
    tag = "admin",
    responses(
       (status = 200, body = ReconfigureAvailableResponse),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 403, content_type = "application/json", body = Error, description = "Forbidden - system:maintain permission required"),
    )
)]
pub async fn get_reconfigure_available(
    claims: Claims,
    State(app_state): State<SharedState>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<ReconfigureAvailableResponse>), AuthError> {
    ensure_system_maintainer(&claims, &app_state, &headers).await?;

    let domain = build_script_availability(
        reconfigure::domain_reconfigure_script_path(),
        reconfigure::domain_reconfigure_use_sudo(),
        "DOMAIN_RECONFIGURE",
    );
    let binaries = build_script_availability(
        reconfigure::binaries_update_script_path(),
        reconfigure::binaries_update_use_sudo(),
        "BINARY_UPDATE",
    );

    let success = domain.available && binaries.available;
    let message = if success {
        "Reconfigure scripts are available".to_string()
    } else {
        "One or more reconfigure scripts are unavailable".to_string()
    };

    Ok((
        StatusCode::OK,
        Json(ReconfigureAvailableResponse {
            success,
            message,
            running_as_root: reconfigure::running_as_root(),
            sudo_available: reconfigure::command_exists("sudo"),
            domain,
            binaries,
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/admin/reconfigure/domain",
    tag = "admin",
    description = "Starts the domain reconfigure script in the background and returns immediately with a success message. The script runs asynchronously (900 second server-side timeout) and its output is logged by the API process; the response confirms the script was launched, not that it finished.",
    request_body = DomainReconfigureRequest,
    responses(
       (status = 200, body = DomainReconfigureResponse),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 403, content_type = "application/json", body = Error, description = "Forbidden - system:maintain permission required"),
       (status = 503, content_type = "application/json", body = Error, description = "Service unavailable"),
    )
 )]
pub async fn reconfigure_domain(
    claims: Claims,
    State(app_state): State<SharedState>,
    headers: HeaderMap,
    Json(request): Json<DomainReconfigureRequest>,
) -> Result<(StatusCode, Json<DomainReconfigureResponse>), AuthError> {
    ensure_system_maintainer(&claims, &app_state, &headers).await?;

    let script_path = reconfigure::domain_reconfigure_script_path();
    let domain = request.domain.trim().to_ascii_lowercase();
    if !reconfigure::is_valid_domain(&domain) {
        return Ok((
            StatusCode::OK,
            Json(DomainReconfigureResponse {
                success: false,
                message: "Invalid domain format".to_string(),
                domain,
                ssl_mode: request
                    .ssl_mode
                    .clone()
                    .unwrap_or_else(|| "letsencrypt".to_string()),
                redirect_url: String::new(),
                script_path,
                output: vec![],
            }),
        ));
    }

    let Some(ssl_mode) = reconfigure::normalized_ssl_mode(request.ssl_mode.as_deref()) else {
        return Ok((
            StatusCode::OK,
            Json(DomainReconfigureResponse {
                success: false,
                message: "Invalid ssl_mode. Allowed: letsencrypt, selfsigned, none".to_string(),
                domain,
                ssl_mode: request.ssl_mode.unwrap_or_default(),
                redirect_url: String::new(),
                script_path,
                output: vec![],
            }),
        ));
    };

    if ssl_mode == "letsencrypt"
        && request
            .email
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .is_none()
    {
        return Ok((
            StatusCode::OK,
            Json(DomainReconfigureResponse {
                success: false,
                message: "Email is required when ssl_mode is letsencrypt".to_string(),
                domain,
                ssl_mode,
                redirect_url: String::new(),
                script_path,
                output: vec![],
            }),
        ));
    }

    if request
        .email
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .is_some_and(|email| !reconfigure::valid_contact_email(email))
    {
        return Ok((
            StatusCode::OK,
            Json(DomainReconfigureResponse {
                success: false,
                message: "Email is not a valid address".to_string(),
                domain,
                ssl_mode,
                redirect_url: String::new(),
                script_path,
                output: vec![],
            }),
        ));
    }

    if !reconfigure::script_exists(&script_path) {
        return Ok((
            StatusCode::OK,
            Json(DomainReconfigureResponse {
                success: false,
                message: format!("Script not found at path: {script_path}"),
                domain,
                ssl_mode,
                redirect_url: String::new(),
                script_path,
                output: vec![],
            }),
        ));
    }
    if !reconfigure::script_executable(&script_path) {
        return Ok((
            StatusCode::OK,
            Json(DomainReconfigureResponse {
                success: false,
                message: format!("Script is not executable: {script_path}"),
                domain,
                ssl_mode,
                redirect_url: String::new(),
                script_path,
                output: vec![],
            }),
        ));
    }

    let use_sudo = match reconfigure::resolve_script_sudo_usage(
        reconfigure::domain_reconfigure_use_sudo(),
        "DOMAIN_RECONFIGURE",
    ) {
        Ok(value) => value,
        Err(message) => {
            return Ok((
                StatusCode::OK,
                Json(DomainReconfigureResponse {
                    success: false,
                    message,
                    domain,
                    ssl_mode,
                    redirect_url: String::new(),
                    script_path,
                    output: vec![],
                }),
            ));
        }
    };

    let mut script_args = vec![
        "--domain".to_string(),
        domain.clone(),
        "--ssl-mode".to_string(),
        ssl_mode.clone(),
    ];
    if let Some(email) = request
        .email
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        script_args.push("--email".to_string());
        script_args.push(email.to_string());
    }
    if let Some(days) = request.self_signed_days {
        script_args.push("--self-signed-days".to_string());
        script_args.push(days.to_string());
    }

    let background_script_path = script_path.clone();
    tokio::spawn(async move {
        let result = reconfigure::run_script_command(
            &background_script_path,
            &script_args,
            use_sudo,
            900,
            "domain reconfigure script",
        )
        .await;
        match result {
            Ok(output) => {
                let lines = reconfigure::summarize_output(&output.stdout, &output.stderr);
                if output.status.success() {
                    eprintln!("domain reconfigure script completed successfully: {lines:?}");
                } else {
                    eprintln!(
                        "domain reconfigure script failed with status {}: {lines:?}",
                        output.status
                    );
                }
            }
            Err(error) => {
                eprintln!("domain reconfigure script execution error: {error:?}");
            }
        }
    });

    let redirect_url = if ssl_mode == "none" {
        format!("http://{domain}")
    } else {
        format!("https://{domain}")
    };

    Ok((
        StatusCode::OK,
        Json(DomainReconfigureResponse {
            success: true,
            message: format!(
                "Domain reconfiguration started for {domain}. The script is running in the background; check the API logs for progress."
            ),
            domain,
            ssl_mode,
            redirect_url,
            script_path,
            output: vec![],
        }),
    ))
}

#[utoipa::path(
    post,
    path = "/admin/reconfigure/binaries",
    summary = "Start a binaries update",
    tag = "admin",
    request_body = BinariesUpdateRequest,
    responses(
       (status = 200, body = BinariesUpdateResponse),
       (status = 401, content_type = "application/json", body = Error, description = "Invalid/expired token (code=6103)"),
       (status = 403, content_type = "application/json", body = Error, description = "Forbidden - system:maintain permission required"),
       (status = 503, content_type = "application/json", body = Error, description = "Service unavailable"),
    )
)]
pub async fn update_binaries(
    claims: Claims,
    State(app_state): State<SharedState>,
    headers: HeaderMap,
    Json(request): Json<BinariesUpdateRequest>,
) -> Result<(StatusCode, Json<BinariesUpdateResponse>), AuthError> {
    ensure_system_maintainer(&claims, &app_state, &headers).await?;

    let script_path = reconfigure::binaries_update_script_path();
    let Some(version) = reconfigure::normalized_release_version(request.version.as_deref()) else {
        return Ok((
            StatusCode::OK,
            Json(BinariesUpdateResponse {
                success: false,
                message: "Invalid version. Allowed chars: [A-Za-z0-9._-], not starting with '.' or '-' and without '..'".to_string(),
                version: request.version.unwrap_or_default(),
                release_base_url: reconfigure::requested_release_base_url(
                    request.release_base_url.as_deref(),
                ),
                arch: request.arch.unwrap_or_default(),
                update_installer: request.update_installer.unwrap_or(false),
                update_api: request.update_api.unwrap_or(true),
                update_webapp: request.update_webapp.unwrap_or(true),
                verify_checksums: request.verify_checksums.unwrap_or(true),
                script_path,
                output: vec![],
            }),
        ));
    };

    let Some(arch) = reconfigure::normalized_arch(request.arch.as_deref()) else {
        return Ok((
            StatusCode::OK,
            Json(BinariesUpdateResponse {
                success: false,
                message: "Invalid arch. Allowed: x86_64, aarch64".to_string(),
                version,
                release_base_url: reconfigure::requested_release_base_url(
                    request.release_base_url.as_deref(),
                ),
                arch: request.arch.unwrap_or_default(),
                update_installer: request.update_installer.unwrap_or(false),
                update_api: request.update_api.unwrap_or(true),
                update_webapp: request.update_webapp.unwrap_or(true),
                verify_checksums: request.verify_checksums.unwrap_or(true),
                script_path,
                output: vec![],
            }),
        ));
    };

    let api_service_name = request
        .api_service_name
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    if api_service_name
        .as_deref()
        .is_some_and(|name| !reconfigure::valid_service_name(name))
    {
        return Ok((
            StatusCode::OK,
            Json(BinariesUpdateResponse {
                success: false,
                message: "Invalid api_service_name. Allowed chars: [A-Za-z0-9@._-], starting with a letter or digit".to_string(),
                version,
                release_base_url: reconfigure::requested_release_base_url(
                    request.release_base_url.as_deref(),
                ),
                arch,
                update_installer: request.update_installer.unwrap_or(false),
                update_api: request.update_api.unwrap_or(true),
                update_webapp: request.update_webapp.unwrap_or(true),
                verify_checksums: request.verify_checksums.unwrap_or(true),
                script_path,
                output: vec![],
            }),
        ));
    }

    let update_installer = request.update_installer.unwrap_or(false);
    let update_api = request.update_api.unwrap_or(true);
    let update_webapp = request.update_webapp.unwrap_or(true);
    let release_base_url =
        match reconfigure::require_checksum_verification(request.verify_checksums).and_then(|()| {
            reconfigure::resolve_release_base_url(
                request.release_base_url.as_deref(),
                &reconfigure::configured_release_base_url(),
            )
        }) {
            Ok(url) => url,
            Err(rejection) => {
                return Ok((
                    StatusCode::OK,
                    Json(BinariesUpdateResponse {
                        success: false,
                        message: rejection.message().to_string(),
                        version,
                        release_base_url: reconfigure::requested_release_base_url(
                            request.release_base_url.as_deref(),
                        ),
                        arch,
                        update_installer,
                        update_api,
                        update_webapp,
                        verify_checksums: request.verify_checksums.unwrap_or(true),
                        script_path,
                        output: vec![],
                    }),
                ));
            }
        };
    let verify_checksums = true;

    if !update_installer && !update_api && !update_webapp {
        return Ok((
            StatusCode::OK,
            Json(BinariesUpdateResponse {
                success: false,
                message: "Nothing to update. Enable at least one of update_installer/update_api/update_webapp".to_string(),
                version,
                release_base_url,
                arch,
                update_installer,
                update_api,
                update_webapp,
                verify_checksums,
                script_path,
                output: vec![],
            }),
        ));
    }

    let use_sudo = match reconfigure::resolve_script_sudo_usage(
        reconfigure::binaries_update_use_sudo(),
        "BINARY_UPDATE",
    ) {
        Ok(value) => value,
        Err(message) => {
            return Ok((
                StatusCode::OK,
                Json(BinariesUpdateResponse {
                    success: false,
                    message,
                    version,
                    release_base_url,
                    arch,
                    update_installer,
                    update_api,
                    update_webapp,
                    verify_checksums,
                    script_path,
                    output: vec![],
                }),
            ));
        }
    };

    let script_args = BinaryUpdatePlan {
        release_base_url: release_base_url.clone(),
        version: version.clone(),
        arch: arch.clone(),
        update_installer,
        update_api,
        update_webapp,
        api_service_name,
    }
    .script_args();

    let output = reconfigure::run_script_command(
        &script_path,
        &script_args,
        use_sudo,
        1800,
        "binary update script",
    )
    .await?;

    let script_lines = reconfigure::summarize_output(&output.stdout, &output.stderr);
    let (success, message) = if output.status.success() {
        (
            true,
            "Application binaries updated successfully".to_string(),
        )
    } else {
        (
            false,
            format!("Binary update script failed with status {}", output.status),
        )
    };

    Ok((
        StatusCode::OK,
        Json(BinariesUpdateResponse {
            success,
            message,
            version,
            release_base_url,
            arch,
            update_installer,
            update_api,
            update_webapp,
            verify_checksums,
            script_path,
            output: script_lines,
        }),
    ))
}
