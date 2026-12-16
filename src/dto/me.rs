// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    dto::{analytics::ModelUsage, common::SortRule},
    models::users::UserStatus,
};
use chrono::NaiveDate;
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
