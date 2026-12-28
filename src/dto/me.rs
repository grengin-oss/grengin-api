// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    dto::{analytics::ModelUsage, common::SortRule},
    models::{
        departments::{ActionOnExceed, BudgetPeriod},
        users::UserStatus,
    },
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum PermissionScope {
    Missing,
    OrgWide,
    Scoped(Vec<Uuid>),
}

#[derive(Serialize, ToSchema)]
pub struct AdministeredDepartmentsResponse {
    pub administered_departments: Vec<Uuid>,
}

#[derive(Serialize, ToSchema)]
pub struct EffectivePermissionsResponse {
    #[schema(value_type = Object)]
    pub permissions: serde_json::Value,
    #[schema(value_type = Object)]
    pub mcp_access: serde_json::Value,
    pub administered_departments: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub struct MeDepartmentUsersResponse {
    pub total: i32,
    pub users: Vec<crate::dto::admin_user::User>,
}

#[derive(Deserialize, ToSchema)]
pub struct OwnUsageQuery {
    pub start_date: Option<NaiveDate>,
    pub end_date: Option<NaiveDate>,
}

#[derive(Debug, PartialEq, Serialize, ToSchema)]
pub struct OwnUsageDay {
    pub date: NaiveDate,
    pub total_requests: i64,
    pub total_tokens: i64,
    pub total_cost: f64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OwnUsage {
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub total_requests: i64,
    pub total_tokens: i64,
    pub total_cost: f64,
    pub by_model: Vec<ModelUsage>,
    pub by_day: Vec<OwnUsageDay>,
}

/// How close the signed-in user's spending department is to its budget, graded the same way the
/// budget notifications are (`low` is 20% or less of the kept share left), so the chat UI and the
/// alerts never disagree.
#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetStatusLevel {
    OnTrack,
    Low,
    Exhausted,
}

/// `GET /me/budget` — the signed-in user's own department budget, shaped for the chat composer's
/// usage meter. Any signed-in user may call it; it only ever returns the caller's own governing
/// department budget, never anyone else's. When the user has no department, or the governing
/// department has no budget configured, only `configured` (false) and `blocked` (false) are sent
/// and the composer falls back to showing spend and context-window usage alone.
#[derive(Debug, Serialize, ToSchema)]
pub struct MyBudgetStatus {
    /// False when there is no budget to show (no department, or an unlimited/unset allocation).
    pub configured: bool,
    /// The department that owns the governing budget (where it is set and shared), when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub department_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub department_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period: Option<BudgetPeriod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_start: Option<DateTime<Utc>>,
    /// When the period rolls over and the budget resets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub period_end: Option<DateTime<Utc>>,
    /// The allocated budget for the period, in USD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<f32>,
    /// Consumed so far this period (`limit - remaining`), in USD.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spent: Option<f32>,
    /// Left to spend this period, in USD, never below zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining: Option<f32>,
    /// `spent / limit`, from 0.0 to 1.0, for the "x% of limit" pill.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_ratio: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<BudgetStatusLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_on_exceed: Option<ActionOnExceed>,
    /// True when new messages are paused: the budget is exhausted and blocks, or a department above
    /// has used up a budget that blocks. Mirrors exactly what the chat stream enforces.
    pub blocked: bool,
}

/// `POST /me/budget/raise-request` — result of asking the people who can raise the budget to do so.
#[derive(Debug, Serialize, ToSchema)]
pub struct BudgetRaiseRequestResponse {
    /// The department a raise was requested for.
    pub department_id: Uuid,
    /// How many budget administrators were newly notified (0 when already requested this period).
    pub notified: usize,
    /// True when a raise was already requested for this department this period, so none was re-sent.
    pub already_requested: bool,
}

#[derive(Serialize, ToSchema)]
pub struct MetadataResponse {
    #[schema(value_type = Object)]
    pub metadata: serde_json::Value,
}

#[derive(Deserialize, ToSchema)]
pub struct UpdateMetadataRequest {
    pub guide_page_count: i32,
}

#[derive(Deserialize, ToSchema)]
pub struct AdministeredDepartmentUsersQuery {
    pub department_id: Option<Uuid>,
    #[serde(default)]
    pub include_sub_department: Option<bool>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub search: Option<String>,
    pub order: Option<String>,
    pub role_id: Option<Uuid>,
    pub status: Option<UserStatus>,
    pub sort: Option<SortRule>,
}
