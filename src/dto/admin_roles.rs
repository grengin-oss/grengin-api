// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use sea_orm::FromQueryResult;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::error::AuthErrorDetailVariant;

#[derive(Serialize, ToSchema)]
pub struct PermissionDto {
    pub id: Uuid,
    pub domain: String,
    pub action: String,
    pub is_scopeable: bool,
    pub description_key: String,
}

#[derive(Serialize, ToSchema)]
pub struct PermissionsResponse {
    pub permissions: Vec<PermissionDto>,
}

#[derive(Serialize, ToSchema)]
pub struct RoleDto {
    pub id: Uuid,
    pub name: String,
    pub is_system: bool,
    pub permissions: Vec<String>,
    pub user_count: u64,
}

#[derive(Serialize, ToSchema)]
pub struct RolesResponse {
    pub roles: Vec<RoleDto>,
}

#[derive(Deserialize, ToSchema)]
pub struct RoleRequest {
    pub name: String,
    pub permissions: Vec<String>,
}

#[derive(Deserialize, ToSchema)]
pub struct RoleUpdateRequest {
    pub name: Option<String>,
    pub permissions: Option<Vec<String>>,
}

#[derive(Serialize, ToSchema)]
pub struct UserRoleAssignmentDto {
    pub id: Uuid,
    pub role_id: Uuid,
    pub role_name: String,
    pub scope_department_id: Option<Uuid>,
    pub assigned_by: Uuid,
    pub created_at: DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub struct UserRoleAssignmentsResponse {
    pub assignments: Vec<UserRoleAssignmentDto>,
}

#[derive(Deserialize, ToSchema)]
pub struct UserRoleAssignmentInput {
    pub role_id: Uuid,
    pub scope_department_id: Option<Uuid>,
}

#[derive(Deserialize, ToSchema)]
pub struct UserRoleAssignmentBatchRequest {
    #[serde(default)]
    pub add: Vec<UserRoleAssignmentInput>,
    #[serde(default)]
    pub remove: Vec<Uuid>,
}

#[derive(Serialize, ToSchema)]
pub struct UserRoleAssignmentBatchResponse {
    pub assignments: Vec<UserRoleAssignmentDto>,
    pub added: Vec<UserRoleAssignmentDto>,
    pub removed: Vec<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoleBatchOperationType {
    Add,
    Remove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RoleBatchFailureReason {
    RoleNotFound,
    DepartmentNotFound,
    AssignmentNotFound,
    NotAllowed,
    DepartmentRequired,
    ScopeConflict,
    AddedAndRemoved,
    LastSuperAdmin,
    ChangedMeanwhile,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct FailedRoleOperation {
    #[serde(rename = "type")]
    pub operation: RoleBatchOperationType,
    pub role_id: Option<Uuid>,
    pub scope_department_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<Uuid>,
    pub reason: RoleBatchFailureReason,
}

#[derive(Serialize, ToSchema)]
pub struct RoleBatchError {
    pub detail: AuthErrorDetailVariant,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_operation: Option<FailedRoleOperation>,
}

#[derive(Serialize)]
pub struct RoleCreatedPayload {
    pub role_id: Uuid,
    pub name: String,
    pub permissions: Vec<String>,
}

#[derive(Serialize)]
pub struct RoleUpdatedPayload {
    pub role_id: Uuid,
    pub name: Option<String>,
    pub permissions: Vec<String>,
}

#[derive(Serialize)]
pub struct RoleDeletedPayload {
    pub role_id: Uuid,
    pub name: String,
}

#[derive(Serialize)]
pub struct RoleAssignmentPayload {
    pub assignment_id: Uuid,
    pub user_id: Uuid,
    pub role_id: Uuid,
    pub scope_department_id: Option<Uuid>,
}

#[derive(Serialize)]
pub struct RoleChangeDeniedPayload {
    pub reason: String,
    pub role_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub scope_department_id: Option<Uuid>,
    pub missing_permissions: Vec<String>,
}

#[derive(Debug, FromQueryResult)]
pub struct RolePermissionRow {
    #[sea_orm(from_alias = "roleId")]
    pub role_id: Uuid,
    pub domain: String,
    pub action: String,
}

#[derive(Debug, FromQueryResult)]
pub struct RoleUserCountRow {
    #[sea_orm(from_alias = "role_id")]
    pub role_id: Uuid,
    #[sea_orm(from_alias = "user_count")]
    pub user_count: i64,
}
