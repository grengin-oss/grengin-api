// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, anyhow};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use rust_decimal::Decimal;
use sea_orm::EntityTrait;
use serde_json::json;
use uuid::Uuid;

use crate::{
    dto::models::ModelInfo,
    models::{
        files::{self, FileUploadStatus},
        messages,
    },
    services::{
        file_storage::{FileWrite, StorageCategory, read_model_bytes, store_file_bytes},
        model_pricing::wallet_cost,
        reply_ledger::charge_unsaved_reply,
    },
    state::SharedState,
};

#[derive(Debug, Clone, Copy, Default)]
pub struct ImageTokenRates {
    pub input: Option<f64>,
    pub cached_input: Option<f64>,
    pub cache_creation: Option<f64>,
    pub output: Option<f64>,
    pub image_input: Option<f64>,
    pub image_cached_input: Option<f64>,
    pub image_output: Option<f64>,
}

impl ImageTokenRates {
    pub fn of(model: Option<&ModelInfo>) -> Self {
        model.map_or_else(Self::default, |model| Self {
            input: model.input_token_rate,
            cached_input: model.cached_input_token_rate,
            cache_creation: model.cache_creation_token_rate,
            output: model.output_token_rate,
            image_input: model.image_input_token_rate,
            image_cached_input: model.image_cached_input_token_rate,
            image_output: model.image_output_token_rate,
        })
    }
}

// Totals are inclusive like the provider reports them: `input` counts cached and image tokens,
// `cached_input` counts cached image tokens, `output` counts image output tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageTokens {
    pub input: u32,
    pub cached_input: u32,
    pub cache_creation: u32,
    pub image_input: u32,
    pub cached_image_input: u32,
    pub output: u32,
    pub image_output: u32,
}

impl ImageTokens {
    pub fn from_usage(usage: &llm_plugin::TokenUsage) -> Self {
        let image_input = usage.image_input_tokens.unwrap_or(0);
        let output = usage.output_tokens.unwrap_or(0);
        Self {
            input: usage.input_tokens.unwrap_or_else(|| {
                usage
                    .text_input_tokens
                    .unwrap_or(0)
                    .saturating_add(image_input)
            }),
            cached_input: usage.cached_input_tokens.unwrap_or(0),
            cache_creation: usage.cache_creation_tokens.unwrap_or(0),
            image_input,
            cached_image_input: usage.cached_image_input_tokens.unwrap_or(0),
            output,
            // An image response without output details generated only image tokens.
            image_output: usage
                .image_output_tokens
                .unwrap_or_else(|| output.saturating_sub(usage.text_output_tokens.unwrap_or(0))),
        }
    }

    // Mirrors the wallet's calculateCost (grengin-website pricing.ts): same buckets and fallbacks.
    pub fn cost(self, rates: ImageTokenRates) -> Decimal {
        let cached_image = self
            .cached_image_input
            .min(self.cached_input)
            .min(self.image_input);
        let image_output = self.image_output.min(self.output);
        let plain_input = (self.input.saturating_add(cached_image))
            .saturating_sub(self.cached_input)
            .saturating_sub(self.cache_creation)
            .saturating_sub(self.image_input);
        let image_input_rate = rates.image_input.or(rates.input);
        let parts = [
            (plain_input, rates.input),
            (
                self.cached_input - cached_image,
                rates.cached_input.or(rates.input),
            ),
            (self.cache_creation, rates.cache_creation.or(rates.input)),
            (self.image_input - cached_image, image_input_rate),
            (cached_image, rates.image_cached_input.or(image_input_rate)),
            (
                self.output - image_output,
                rates.output.or(rates.image_output),
            ),
            (image_output, rates.image_output.or(rates.output)),
        ];
        wallet_cost(parts)
    }

    pub fn total_input(self) -> i32 {
        i32::try_from(self.input).unwrap_or(i32::MAX)
    }

    pub fn total_output(self) -> i32 {
        i32::try_from(self.output).unwrap_or(i32::MAX)
    }
}

pub struct SavedImage {
    pub file_id: Uuid,
    pub content_type: String,
}

// A failure after the provider billed the request still carries what it billed.
#[derive(Debug)]
pub struct ImageGenFailure {
    pub error: anyhow::Error,
    pub billed: Option<ImageTokens>,
}

impl From<anyhow::Error> for ImageGenFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            billed: None,
        }
    }
}

pub async fn generate_and_save(
    app_state: &SharedState,
    user_id: Uuid,
    provider: &dyn llm_plugin::ProviderPlugin,
    provider_key: &str,
    model: &str,
    prompt: &str,
    input_file_ids: &[Uuid],
    count: u8,
) -> Result<(Vec<SavedImage>, ImageTokens), ImageGenFailure> {
    let input_images = load_input_images(app_state, user_id, input_file_ids).await?;
    let generator = provider
        .images()
        .ok_or_else(|| anyhow!("provider does not support image generation: {provider_key}"))?;
    let response = generator
        .generate(llm_plugin::ImageRequest {
            model: llm_plugin::ModelId::new(model),
            prompt: prompt.to_string(),
            input_images,
            count,
            size: None,
            quality: None,
            options: serde_json::Value::Null,
        })
        .await
        .map_err(|error| ImageGenFailure {
            error: anyhow!(
                "provider image request failed ({})",
                crate::services::provider_chat::provider_error_class(&error)
            ),
            billed: error.billed_usage().map(ImageTokens::from_usage),
        })?;
    let tokens = ImageTokens::from_usage(&response.usage.unwrap_or_default());
    let results = response.images;

    let mut saved = Vec::with_capacity(results.len());
    for result in results {
        let file_id = Uuid::new_v4();
        let ext = if result.media_type == "image/png" {
            "png"
        } else {
            "webp"
        };
        let filename = format!("{file_id}.{ext}");
        store_file_bytes(
            &app_state.database,
            &app_state.settings.file_storage_root,
            user_id,
            FileWrite {
                id: file_id,
                category: StorageCategory::Image,
                name: &filename,
                content_type: &result.media_type,
                bytes: &result.bytes,
                content_sha256: None,
                description: None,
                metadata: Some(json!({
                    "prompt": prompt,
                    "model": model,
                    "provider": provider_key,
                })),
            },
        )
        .await
        .map_err(|error| ImageGenFailure {
            error: anyhow!("save generated image: {error:?}"),
            billed: Some(tokens),
        })?;

        saved.push(SavedImage {
            file_id,
            content_type: result.media_type,
        });
    }
    Ok((saved, tokens))
}

// Records the spend of an image request that produced no message, as the wallet charged it.
pub async fn charge_failed_image(
    app_state: &SharedState,
    user_id: Uuid,
    provider_key: &str,
    model: &str,
    tokens: ImageTokens,
    rates: ImageTokenRates,
) {
    let cost = tokens.cost(rates);
    if cost <= Decimal::ZERO {
        return;
    }
    let (input, output) = (tokens.total_input(), tokens.total_output());
    let reply = messages::ActiveModel {
        id: sea_orm::ActiveValue::Set(Uuid::new_v4()),
        model_provider: sea_orm::ActiveValue::Set(provider_key.to_string()),
        model_name: sea_orm::ActiveValue::Set(model.to_string()),
        request_tokens: sea_orm::ActiveValue::Set(input),
        response_tokens: sea_orm::ActiveValue::Set(output),
        total_tokens: sea_orm::ActiveValue::Set(input.saturating_add(output)),
        cost: sea_orm::ActiveValue::Set(cost),
        ..Default::default()
    };
    charge_unsaved_reply(&app_state.database, user_id, &reply).await;
}

async fn load_input_images(
    app_state: &SharedState,
    user_id: Uuid,
    file_ids: &[Uuid],
) -> anyhow::Result<Vec<llm_plugin::InputImage>> {
    let mut images = Vec::with_capacity(file_ids.len());
    for &id in file_ids {
        let file = files::Entity::find_by_id(id)
            .one(&app_state.database)
            .await
            .context("db lookup input image")?
            .filter(|file| can_use_input_image(file, user_id))
            .ok_or_else(|| anyhow!("input image file not found: {id}"))?;
        let bytes = read_model_bytes(&app_state.settings.file_storage_root, &file)
            .await
            .map_err(|error| anyhow!("read input image {id}: {error:?}"))?;
        images.push(llm_plugin::InputImage {
            data: BASE64.encode(bytes),
            media_type: file.content_type,
            filename: Some(file.name),
        });
    }
    Ok(images)
}

// Same rule as read_file_for_user: owner only, and never a soft-deleted file.
fn can_use_input_image(file: &files::Model, user_id: Uuid) -> bool {
    file.user_id == user_id && file.status == FileUploadStatus::Uploaded
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn usd(value: &str) -> Decimal {
        Decimal::from_str_exact(value).unwrap()
    }

    const GPT_IMAGE_1_5: ImageTokenRates = ImageTokenRates {
        input: Some(5.0),
        cached_input: Some(1.25),
        cache_creation: None,
        output: Some(10.0),
        image_input: Some(8.0),
        image_cached_input: Some(2.0),
        image_output: Some(32.0),
    };

    // Each case matches calculateCost in the gateway's workers/src/services/pricing.ts.
    #[test]
    fn image_tokens_are_priced_like_the_wallet() {
        let edit = ImageTokens {
            input: 1_200,
            image_input: 1_000,
            output: 1_000,
            image_output: 1_000,
            ..ImageTokens::default()
        };
        assert_eq!(edit.cost(GPT_IMAGE_1_5), usd("0.041"));
        let cached = ImageTokens {
            cached_input: 700,
            cached_image_input: 500,
            ..edit
        };
        // 0 plain text, 200 cached text, 500 image, 500 cached image, 1,000 image output.
        assert_eq!(cached.cost(GPT_IMAGE_1_5), usd("0.03725"));
        let text_output = ImageTokens {
            output: 100,
            image_output: 90,
            ..ImageTokens::default()
        };
        assert_eq!(text_output.cost(GPT_IMAGE_1_5), usd("0.00298"));
        let catalog_gap = ImageTokenRates {
            input: Some(5.0),
            output: Some(30.0),
            ..ImageTokenRates::default()
        };
        assert_eq!(cached.cost(catalog_gap), usd("0.036"));
        assert_eq!(
            ImageTokens {
                input: 1,
                cached_input: 1,
                ..ImageTokens::default()
            }
            .cost(GPT_IMAGE_1_5),
            usd("0.000002"),
            "rounded up to a whole microdollar"
        );
    }

    #[test]
    fn provider_usage_maps_to_inclusive_image_buckets() {
        let usage = |output_details: (Option<u32>, Option<u32>)| llm_plugin::TokenUsage {
            input_tokens: Some(1_200),
            image_input_tokens: Some(1_000),
            cached_input_tokens: Some(700),
            cached_image_input_tokens: Some(500),
            output_tokens: Some(100),
            text_output_tokens: output_details.0,
            image_output_tokens: output_details.1,
            ..Default::default()
        };
        let tokens = ImageTokens::from_usage(&usage((None, None)));
        assert_eq!(
            tokens,
            ImageTokens {
                input: 1_200,
                cached_input: 700,
                cache_creation: 0,
                image_input: 1_000,
                cached_image_input: 500,
                output: 100,
                image_output: 100,
            },
            "without output details every output token is an image token"
        );
        assert_eq!(
            ImageTokens::from_usage(&usage((Some(10), None))).image_output,
            90
        );
        assert_eq!(
            ImageTokens::from_usage(&usage((Some(10), Some(70)))).image_output,
            70
        );
        let split_only = llm_plugin::TokenUsage {
            text_input_tokens: Some(200),
            image_input_tokens: Some(1_000),
            ..Default::default()
        };
        assert_eq!(ImageTokens::from_usage(&split_only).input, 1_200);
    }

    #[test]
    fn subsets_larger_than_their_totals_never_go_negative() {
        let reported = ImageTokens {
            input: 10,
            cached_input: 50,
            image_input: 40,
            cached_image_input: 60,
            output: 5,
            image_output: 9,
            ..ImageTokens::default()
        };
        assert!(reported.cost(GPT_IMAGE_1_5) >= Decimal::ZERO);
    }

    fn stored_file(owner: Uuid, status: FileUploadStatus) -> files::Model {
        let now = Utc::now();
        files::Model {
            id: Uuid::new_v4(),
            user_id: owner,
            name: "input.png".to_string(),
            content_type: "image/png".to_string(),
            size: 1,
            local_path: "input.png".to_string(),
            description: None,
            url: None,
            sha256: None,
            status,
            created_at: now,
            updated_at: now,
            metadata: None,
        }
    }

    #[test]
    fn owner_can_use_uploaded_input_image() {
        let owner = Uuid::new_v4();
        assert!(can_use_input_image(
            &stored_file(owner, FileUploadStatus::Uploaded),
            owner
        ));
    }

    #[test]
    fn other_user_cannot_use_input_image() {
        let file = stored_file(Uuid::new_v4(), FileUploadStatus::Uploaded);
        assert!(!can_use_input_image(&file, Uuid::new_v4()));
    }

    #[test]
    fn owner_cannot_use_deleted_input_image() {
        let owner = Uuid::new_v4();
        assert!(!can_use_input_image(
            &stored_file(owner, FileUploadStatus::Deleted),
            owner
        ));
    }
}
