// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use sea_orm::JsonValue;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::models::mcp_access_policies::{McpAccessType, McpPermission};
use crate::models::mcp_servers::{McpDefaultAccess, McpTransportType};

#[derive(Debug, Deserialize)]
pub struct ListServersQuery {
    pub status: Option<String>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ListPublicMcpServersQuery {
    pub connected: Option<bool>,
    pub transport_type: Option<McpTransportType>,
    pub chat_tools: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ListExecutionsQuery {
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub tool_name: Option<String>,
    pub is_error: Option<bool>,
    pub user_id: Option<Uuid>,
}

#[derive(Deserialize)]
pub struct ListToolsQuery {
    pub server_id: Option<Uuid>,
    pub search: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct McpAuthorizeQuery {
    pub redirect_uri: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct McpOauthCallbackQuery {
    pub code: Option<String>,
    pub state: String,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct McpServer {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub transport_type: McpTransportType,
    #[schema(value_type = Object)]
    pub connection_config: JsonValue,
    pub client_id: Option<String>,
    pub client_secret_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "client_secret_preview")]
    #[schema(value_type = String, rename = "client_secret_preview")]
    pub client_secret_preview: Option<String>,
    pub url: Option<String>,
    pub enabled: bool,
    pub status: Option<String>,
    pub status_message: Option<String>,
    pub tool_count: i32,
    pub default_access: McpDefaultAccess,
    pub connected: bool,
    pub last_connected_at: Option<DateTime<Utc>>,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpToolSummary {
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpServerCatalogEntry {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub transport_type: McpTransportType,
    pub icon: Option<String>,
    pub tools: Vec<McpToolSummary>,
    pub connected: bool,
    pub integration: crate::dto::connector_console::ConnectorIntegration,
    pub connection_state: crate::dto::connector_console::ConnectorConnectionState,
    pub enabled_in_chat: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpServerCatalogResponse {
    pub servers: Vec<McpServerCatalogEntry>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpChatPreferenceUpdate {
    pub enabled_in_chat: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpChatPreference {
    pub server_id: Uuid,
    pub enabled_in_chat: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct McpServerCreate {
    pub name: String,
    pub description: Option<String>,
    pub icon: Option<String>,
    pub transport_type: McpTransportType,
    #[schema(value_type = Object)]
    pub connection_config: JsonValue,
    pub client_id: Option<String>,
    /// Plaintext secret; encrypted before persisting.
    pub client_secret: Option<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    pub default_access: Option<McpDefaultAccess>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct McpServerUpdate {
    pub name: Option<String>,
    pub transport_type: Option<McpTransportType>,
    pub description: Option<String>,
    pub icon: Option<String>,
    #[schema(value_type = Object)]
    pub connection_config: Option<JsonValue>,
    pub client_id: Option<String>,
    /// Plaintext secret; encrypted before persisting.
    pub client_secret: Option<String>,
    pub url: Option<String>,
    pub enabled: Option<bool>,
    pub default_access: Option<McpDefaultAccess>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PaginatedMcpServers {
    pub servers: Vec<McpServer>,
    pub total: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpServerTestResult {
    pub success: bool,
    pub message: Option<String>,
    pub latency_ms: Option<i32>,
    pub available_tools: Option<i32>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpSyncResult {
    pub success: bool,
    pub tools_added: Option<i32>,
    pub tools_updated: Option<i32>,
    pub tools_removed: Option<i32>,
    pub total_tools: Option<i32>,
    pub synced_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct McpTool {
    pub id: Uuid,
    pub server_id: Uuid,
    pub server_name: String,
    pub name: String,
    pub original_name: String,
    pub description: Option<String>,
    #[schema(value_type = Object)]
    pub input_schema: JsonValue,
    #[schema(value_type = Object)]
    pub parameters: JsonValue,
    pub enabled: bool,
    pub is_read_only: bool,
    pub inherit_access_from_server: bool,
    pub last_synced_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpTools {
    pub tools: Vec<McpTool>,
    pub total: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpToolExecution {
    pub id: Uuid,
    pub server_id: Uuid,
    pub server_name: String,
    pub tool_name: String,
    pub conversation_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub user_email: Option<String>,
    pub is_error: bool,
    pub duration_ms: Option<i32>,
    pub executed_at: DateTime<Utc>,
}

// What the caller's own tool call sent and got back.
#[derive(Debug, Serialize, ToSchema)]
pub struct McpExecutionData {
    pub execution_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub arguments: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub result: Option<JsonValue>,
    pub is_error: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PaginatedMcpToolExecutions {
    pub executions: Vec<McpToolExecution>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpAccessRule {
    pub id: Option<Uuid>,
    pub access_type: McpAccessType,
    pub role_id: Option<Uuid>,
    pub role_name: Option<String>,
    pub department_id: Option<Uuid>,
    pub department_name: Option<String>,
    pub user_id: Option<Uuid>,
    pub user_email: Option<String>,
    pub permission: McpPermission,
    pub inherit_departments: bool,
    /// Computed priority for display (read-only).
    pub priority: i32,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct McpAccessRuleInput {
    pub access_type: McpAccessType,
    pub role_id: Option<Uuid>,
    pub role_name: Option<String>,
    pub department_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub permission: McpPermission,
    pub inherit_departments: Option<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpServerAccessList {
    pub server_id: Uuid,
    pub server_name: String,
    pub default_access: McpDefaultAccess,
    pub rules: Vec<McpAccessRule>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct McpServerAccessUpdate {
    pub default_access: Option<McpDefaultAccess>,
    pub rules: Option<Vec<McpAccessRuleInput>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpToolAccess {
    pub tool_id: Uuid,
    pub tool_name: String,
    pub server_id: Uuid,
    pub inherit_from_server: bool,
    pub rules: Vec<McpAccessRule>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct McpToolAccessUpdate {
    pub inherit_from_server: Option<bool>,
    pub rules: Option<Vec<McpAccessRuleInput>>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct BulkToolAccessUpdate {
    pub tools: Vec<ToolAccessUpdateItem>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ToolAccessUpdateItem {
    pub tool_id: Uuid,
    pub inherit_from_server: Option<bool>,
    pub rules: Option<Vec<McpAccessRuleInput>>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum McpResolvedVia {
    UserRule,
    DepartmentRule,
    DepartmentInherited,
    RoleRule,
    ServerDefault,
    ToolDefault,
    InheritedFromServer,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpEffectiveToolAccess {
    pub tool_id: Uuid,
    pub tool_name: String,
    pub permission: McpPermission,
    pub resolved_via: McpResolvedVia,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpEffectiveServerAccess {
    pub server_id: Uuid,
    pub server_name: String,
    pub permission: McpPermission,
    pub resolved_via: McpResolvedVia,
    pub tools: Vec<McpEffectiveToolAccess>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpEffectiveAccessResponse {
    pub servers: Vec<McpEffectiveServerAccess>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BulkToolAccessUpdateResponse {
    pub updated_count: usize,
    pub tools: Vec<McpToolAccess>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpUserConnections {
    pub connections: Vec<McpUserConnection>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpUserConnection {
    pub server_id: Uuid,
    pub server_name: String,
    pub description: Option<String>,
    pub connected: bool,
    pub connected_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub scopes: Option<Vec<String>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpAuthorize {
    pub success: bool,
    pub authorization_url: Option<String>,
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_connection_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<crate::models::connectors::ConnectorStatus>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct McpCredentialRequest {
    pub credential: String,
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpDisconnect {
    pub success: bool,
    pub message: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct McpOauthCallback {
    pub success: bool,
    pub server_id: Uuid,
    pub status: String,
}
