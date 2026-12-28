// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    handlers::me::{
        get_my_administered_department_analytics, get_my_administered_department_members,
        get_my_administered_department_user_analytics, get_my_administered_departments_list,
        get_my_administered_departments_tree, get_my_budget, get_my_metadata, get_my_permissions,
        get_my_usage, request_my_budget_raise, update_my_metadata,
    },
    handlers::me_prompts::{
        get_my_system_prompt, reset_my_system_prompt, set_my_system_prompt, submit_prompt_feedback,
    },
    handlers::notifications::{
        list_my_notifications, mark_notification_read, stream_my_notifications,
    },
    state::SharedState,
};
use axum::{
    Router,
    routing::{get, post},
};

pub fn me_routes() -> Router<SharedState> {
    Router::new()
        .route("/me/permissions", get(get_my_permissions))
        .route("/me/usage", get(get_my_usage))
        .route("/me/budget", get(get_my_budget))
        .route("/me/budget/raise-request", post(request_my_budget_raise))
        .route("/me/notifications", get(list_my_notifications))
        .route("/me/notifications/stream", get(stream_my_notifications))
        .route(
            "/me/notifications/{notification_id}/read",
            post(mark_notification_read),
        )
        .route(
            "/me/analytics/administered-departments",
            get(get_my_administered_department_analytics),
        )
        .route(
            "/me/administered-departments",
            get(get_my_administered_departments_list),
        )
        .route(
            "/me/administered-departments/tree",
            get(get_my_administered_departments_tree),
        )
        .route(
            "/me/administered-departments/users",
            get(get_my_administered_department_members),
        )
        .route(
            "/me/analytics/administered-departments/users",
            get(get_my_administered_department_user_analytics),
        )
        .route(
            "/me/system-prompt",
            get(get_my_system_prompt)
                .put(set_my_system_prompt)
                .delete(reset_my_system_prompt),
        )
        .route("/me/system-prompt/feedback", post(submit_prompt_feedback))
        .route("/me/metadata", get(get_my_metadata).put(update_my_metadata))
}
