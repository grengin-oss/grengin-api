// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::{IntoParams, ToSchema};

use crate::models::departments::{ActionOnExceed, BudgetPeriod};

#[derive(Serialize, Deserialize, Clone, ToSchema, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ModelType {
    TextGenerator,
    ImageGenerator,
    TextEmbedder,
}

#[derive(Serialize, ToSchema)]
pub struct ModelsResponse {
    pub providers: Vec<ProviderInfo>,
    pub global_attachments: GlobalAttachments,
    pub specialties: Vec<SpecialtyInfo>,
    pub price_tiers: Vec<PriceTierInfo>,
    // Absent when the user's team has no budget (unlimited) or belongs to no department.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<TeamBudget>,
}

#[derive(Serialize, Clone, Copy, ToSchema, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum TeamBudgetStatus {
    Healthy,
    Low,
    Exhausted,
}

// The team's shared pool for the current period, in USD.
#[derive(Serialize, Clone, ToSchema, PartialEq, Debug)]
pub struct TeamBudget {
    pub period: BudgetPeriod,
    #[schema(example = 25.0)]
    pub limit: f64,
    #[schema(example = 6.6)]
    pub used: f64,
    #[schema(example = 18.4)]
    pub remaining: f64,
    pub resets_at: DateTime<Utc>,
    pub status: TeamBudgetStatus,
    pub on_exceed: ActionOnExceed,
}

#[derive(Deserialize, IntoParams, ToSchema)]
pub struct ModelsQuery {
    #[param(example = "fr-CA")]
    pub locale: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, ToSchema, PartialEq, Debug)]
pub struct SpecialtyInfo {
    pub id: String,
    pub label: String,
    pub description: String,
}

#[derive(Serialize, Deserialize, Clone, ToSchema, PartialEq, Debug)]
pub struct PriceTierInfo {
    pub id: String,
    pub label: String,
}

#[derive(Serialize, Clone, ToSchema, PartialEq, Debug)]
pub struct GlobalAttachments {
    #[schema(example = json!(["image/*", "application/pdf", ".txt"]))]
    pub accepted_types: Vec<String>,
    pub max_file_size_bytes: u64,
    pub max_files_per_message: usize,
}

impl ModelsResponse {
    pub fn get_icons<S: Into<String>>(&self, provider: S) -> (Option<String>, Option<String>) {
        let provider_key = provider.into();
        let provider = self
            .providers
            .iter()
            .find(|provider| provider.key == provider_key);
        let icon = provider.map(|provider| provider.icon.clone());
        let icon_dark = provider.map(|provider| provider.icon_dark.clone());
        (icon, icon_dark)
    }
}

#[derive(Serialize, Clone, ToSchema)]
pub struct ProviderInfo {
    pub key: String,
    pub name: String,
    pub icon: String,
    pub icon_dark: String,
    pub status: String,
    pub models: Vec<ModelInfo>,
}

#[derive(Serialize, Clone, ToSchema)]
pub struct ModelInfo {
    pub key: String,
    pub name: String,
    pub engine: String,
    pub model_type: ModelType,
    pub specialty: String,
    // Every catalog translation, kept in the shared cache; responses carry `summary` only.
    #[serde(skip)]
    pub summaries: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_tier: Option<String>,
    pub recommended: bool,
    pub r#default: bool,
    // Orders the picker newest first; the catalog date, borrowed by plugin and gateway models.
    #[serde(skip)]
    pub launch_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_token_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_token_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_input_token_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_cached_input_token_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_output_token_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_token_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_token_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<i32>,
    // Every chat model streams; the flag stays internal (admin capabilities) and is not sent to clients.
    #[serde(skip)]
    pub supports_streaming: bool,
    pub supports_tools: bool,
    pub supports_reasoning: bool,
    pub supports_vision: bool,
    pub supports_audio: bool,
    pub supports_pdf_native: bool,
    pub supports_web_search: bool,
    pub supports_multiple_images: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_images: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_per_image: Option<f64>,
}
