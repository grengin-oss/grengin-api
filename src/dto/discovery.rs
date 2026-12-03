// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::{IntoParams, ToSchema};

#[derive(Debug, Deserialize, IntoParams)]
pub struct DiscoveryQuery {
    /// A major version such as `1`, or an exact release such as `1.1.1`.
    pub version: Option<String>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct DiscoveryVersion {
    pub version: String,
    pub schema_version: String,
    pub contract_version: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct DiscoveryProviderSummary {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub status: String,
    pub icon: Option<String>,
    pub icon_dark: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Suites only: the single-app connector plugins this connector combines behind one sign-in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    pub selected_version: String,
    pub latest_version: String,
    pub available_versions: Vec<DiscoveryVersion>,
    /// AI providers only: chat and image models the catalog lists, whether or not the provider is
    /// installed. Absent when the model catalog is unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_count: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryCategory {
    pub id: String,
    pub label: String,
    pub description: String,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct DiscoveryListResponse {
    pub distribution_version: String,
    pub catalog_type: String,
    pub catalog_version: String,
    pub providers: Vec<DiscoveryProviderSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<DiscoveryCategory>,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct AuthProviderDiscoveryResponse {
    pub distribution_version: String,
    pub id: String,
    pub version: String,
    pub schema_version: String,
    pub configuration_version: String,
    pub sha256: String,
    #[schema(value_type = Object)]
    pub template: Value,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct AiProviderDiscoveryResponse {
    pub distribution_version: String,
    pub id: String,
    pub version: String,
    pub manifest_version: String,
    pub sha256: String,
    #[schema(value_type = Object)]
    pub plugin: Value,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct ConnectorPluginDiscoveryResponse {
    pub distribution_version: String,
    pub id: String,
    pub version: String,
    pub manifest_version: String,
    pub runtime_version: String,
    pub sha256: String,
    #[schema(value_type = Object)]
    pub tool_groups: Value,
    #[schema(value_type = Vec<Object>)]
    pub topic_groups: Value,
    #[schema(value_type = Object)]
    pub plugin: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub installation: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installation_sha256: Option<String>,
}
