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
    error::AppError,
    models::{
        files::{self, FileUploadStatus},
        messages,
    },
    services::{
        file_storage::{FileWrite, StorageCategory, read_model_bytes, store_file_bytes},
        message_helpers::EditInProgress,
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
    pub per_image: Option<f64>,
}

impl ImageTokenRates {
    // Only the provider's own model list carries a per-image price; the catalog never does.
    pub fn of(catalog: Option<&ModelInfo>, plugin: Option<&ModelInfo>) -> Self {
        let per_image = catalog
            .and_then(|model| model.price_per_image)
            .or_else(|| plugin.and_then(|model| model.price_per_image));
        let model = catalog.or(plugin);
        model.map_or_else(Self::default, |model| Self {
            input: model.input_token_rate,
            cached_input: model.cached_input_token_rate,
            cache_creation: model.cache_creation_token_rate,
            output: model.output_token_rate,
            image_input: model.image_input_token_rate,
            image_cached_input: model.image_cached_input_token_rate,
            image_output: model.image_output_token_rate,
            per_image,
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
    pub images: u32,
}

// What one 1024x1024 image costs in output tokens, for providers that report no usage: Gemini
// documents 1,290 and OpenAI's medium quality is 1,056.
const ESTIMATED_IMAGE_TOKENS: u32 = 1_290;

impl ImageTokens {
    fn of_response(usage: Option<&llm_plugin::TokenUsage>, images: usize) -> Self {
        Self {
            images: u32::try_from(images).unwrap_or(u32::MAX),
            ..usage.map(Self::from_usage).unwrap_or_default()
        }
    }

    // Some providers, and every plugin that returns the image as raw bytes, report no usage, and
    // some report only what went in or the text that came with the image. Such images are estimated,
    // so they are never free. Output reported without a split may already contain the images, so it
    // counts towards the estimate instead of being charged again as text.
    fn output_split(self) -> (u32, u32) {
        if self.images == 0 || self.image_output > 0 {
            let image = self.image_output.min(self.output);
            return (self.output - image, image);
        }
        let image = self.images.saturating_mul(ESTIMATED_IMAGE_TOKENS);
        (self.output.saturating_sub(image), image)
    }

    // The price per image replaces an estimate, and covers reported image output that has no rate
    // of its own.
    fn price_per_image(self, rates: ImageTokenRates) -> Option<f64> {
        rates
            .per_image
            .filter(|price| price.is_finite() && *price > 0.0 && self.images > 0)
            .filter(|_| self.image_output == 0 || rates.image_output.is_none())
    }

    pub fn from_usage(usage: &llm_plugin::TokenUsage) -> Self {
        let image_input = usage.image_input_tokens.unwrap_or(0);
        let image_output = usage.image_output_tokens.unwrap_or(0);
        // A plugin may map the split without the total. A total can't be less than its image part.
        let output = usage
            .output_tokens
            .unwrap_or_else(|| {
                usage
                    .text_output_tokens
                    .unwrap_or(0)
                    .saturating_add(image_output)
            })
            .max(image_output);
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
            // The plugin runtime decides, like the gateway, when unsplit output is all image.
            image_output,
            images: 0,
        }
    }

    // Reported usage mirrors the wallet's calculateCost (grengin-website pricing.ts): same buckets
    // and fallbacks.
    pub fn cost(self, rates: ImageTokenRates) -> Decimal {
        let cached_image = self
            .cached_image_input
            .min(self.cached_input)
            .min(self.image_input);
        let (text_output, image_output) = self.output_split();
        let image_charge = match self.price_per_image(rates) {
            Some(price) => (self.images, Some(price * 1_000_000.0)),
            None => (image_output, rates.image_output.or(rates.output)),
        };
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
            (text_output, rates.output.or(rates.image_output)),
            image_charge,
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

// Used when neither the catalog nor the provider says how many images one request may ask for.
const DEFAULT_MAX_IMAGES: u8 = 10;

pub fn requested_image_count(
    requested: Option<u8>,
    catalog: Option<&ModelInfo>,
    plugin: Option<&ModelInfo>,
) -> Result<u8, AppError> {
    let requested = requested.unwrap_or(1).max(1);
    if !catalog
        .or(plugin)
        .is_some_and(|model| model.supports_multiple_images)
    {
        return Ok(1);
    }
    let limit = catalog
        .and_then(|model| model.max_images)
        .or_else(|| plugin.and_then(|model| model.max_images))
        .map_or(DEFAULT_MAX_IMAGES, |limit| {
            u8::try_from(limit.max(1)).unwrap_or(u8::MAX)
        });
    if requested > limit {
        return Err(AppError::ValidationInvalidField {
            field: "image_count",
        });
    }
    Ok(requested)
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

pub enum ImageTurn {
    Generated(Vec<SavedImage>, ImageTokens),
    // A newer edit of the same message took over before the provider was called.
    Superseded,
}

pub async fn generate_and_save(
    app_state: &SharedState,
    user_id: Uuid,
    edit: Option<&EditInProgress>,
    provider: &dyn llm_plugin::ProviderPlugin,
    provider_key: &str,
    model: &str,
    prompt: &str,
    input_file_ids: &[Uuid],
    count: u8,
) -> Result<ImageTurn, ImageGenFailure> {
    let input_images = load_input_images(app_state, user_id, input_file_ids).await?;
    let generator = provider
        .images()
        .ok_or_else(|| anyhow!("provider does not support image generation: {provider_key}"))?;
    // The call is paid for, so an edit that can't be confirmed as the latest one doesn't make it.
    if let Some(edit) = edit
        && edit
            .is_superseded(&app_state.database)
            .await
            .map_err(|_| anyhow!("could not check whether this edit is still the latest one"))?
    {
        return Ok(ImageTurn::Superseded);
    }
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
    let tokens = ImageTokens::of_response(response.usage.as_ref(), response.images.len());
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
    Ok(ImageTurn::Generated(saved, tokens))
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        per_image: Some(0.04),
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
                image_output: 0,
                images: 0,
            },
            "Gemini text with no IMAGE entry is billed at the text rate"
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
    fn images_without_reported_usage_cost_the_price_per_image() {
        let silent = ImageTokens::of_response(None, 3);
        assert_eq!(silent.cost(GPT_IMAGE_1_5), usd("0.12"));
        let zeroed = ImageTokens::of_response(Some(&llm_plugin::TokenUsage::default()), 1);
        assert_eq!(zeroed.cost(GPT_IMAGE_1_5), usd("0.04"));
        let metered = llm_plugin::TokenUsage {
            output_tokens: Some(1_000),
            image_output_tokens: Some(1_000),
            ..Default::default()
        };
        assert_eq!(
            ImageTokens::of_response(Some(&metered), 3).cost(GPT_IMAGE_1_5),
            usd("0.032")
        );
        assert_eq!(silent.cost(ImageTokenRates::default()), Decimal::ZERO);
        let no_flat_price = ImageTokenRates {
            per_image: None,
            ..GPT_IMAGE_1_5
        };
        assert_eq!(
            silent.cost(no_flat_price),
            usd("0.12384"),
            "three images estimated at 1,290 output tokens each"
        );
        let failed = ImageTokens::from_usage(&llm_plugin::TokenUsage::default());
        assert_eq!(failed.cost(no_flat_price), Decimal::ZERO, "no image came");
        let input_only = llm_plugin::TokenUsage {
            input_tokens: Some(200),
            output_tokens: Some(0),
            ..Default::default()
        };
        assert_eq!(
            ImageTokens::of_response(Some(&input_only), 2).cost(GPT_IMAGE_1_5),
            usd("0.081"),
            "200 input tokens and two images at the flat price"
        );
    }

    #[test]
    fn an_image_returned_with_only_text_usage_is_still_charged() {
        let rates = ImageTokenRates {
            per_image: None,
            ..GPT_IMAGE_1_5
        };
        let reported = |output, image_output| {
            let usage = llm_plugin::TokenUsage {
                output_tokens: Some(output),
                image_output_tokens: image_output,
                ..Default::default()
            };
            ImageTokens::of_response(Some(&usage), 1)
        };
        for image_output in [None, Some(0)] {
            assert_eq!(
                reported(50, image_output).cost(rates),
                usd("0.04128"),
                "one image estimated at 1,290 tokens"
            );
        }
        assert_eq!(
            reported(1_690, None).cost(rates),
            usd("0.04528"),
            "an unsplit total contains the image: 1,290 image tokens and 400 of text"
        );
        assert_eq!(reported(50, None).cost(GPT_IMAGE_1_5), usd("0.04"));
        assert_eq!(
            reported(1_690, Some(1_120)).cost(rates),
            usd("0.04154"),
            "reported image output is never replaced by the estimate"
        );
    }

    #[test]
    fn reported_image_output_counts_without_a_matching_total() {
        let reported = |output, text, image| {
            let usage = llm_plugin::TokenUsage {
                output_tokens: output,
                text_output_tokens: text,
                image_output_tokens: image,
                ..Default::default()
            };
            ImageTokens::of_response(Some(&usage), 1)
        };
        for output in [None, Some(0)] {
            let tokens = reported(output, None, Some(900));
            assert_eq!(tokens.cost(GPT_IMAGE_1_5), usd("0.0288"), "{output:?}");
            assert_eq!(tokens.total_output(), 900);
        }
        assert_eq!(
            reported(None, Some(100), Some(900)).cost(GPT_IMAGE_1_5),
            usd("0.0298"),
            "100 text tokens at the text rate"
        );
    }

    #[test]
    fn a_model_priced_only_per_image_charges_for_every_image() {
        let flat = ImageTokenRates {
            per_image: Some(0.04),
            ..ImageTokenRates::default()
        };
        let metered = llm_plugin::TokenUsage {
            input_tokens: Some(200),
            output_tokens: Some(2_000),
            image_output_tokens: Some(2_000),
            ..Default::default()
        };
        let tokens = ImageTokens::of_response(Some(&metered), 2);
        assert_eq!(tokens.cost(flat), usd("0.08"));
        assert_eq!(ImageTokens::of_response(None, 2).cost(flat), usd("0.08"));
        let with_text_rates = ImageTokenRates {
            input: Some(5.0),
            output: Some(10.0),
            ..flat
        };
        assert_eq!(
            tokens.cost(with_text_rates),
            usd("0.081"),
            "the text rate would undercharge the images"
        );
    }

    #[test]
    fn image_counts_stay_within_the_models_limit() {
        let model = |several, max_images| {
            let mut model = crate::services::chat_stream_helpers::tests::model("m", "m", "M");
            model.supports_multiple_images = several;
            model.max_images = max_images;
            model
        };
        let single = model(false, Some(4));
        let capped = model(true, Some(4));
        let unknown = model(true, None);
        let count = |requested, model| requested_image_count(requested, Some(model), None).ok();
        assert_eq!(count(Some(200), &single), Some(1));
        assert_eq!(count(None, &capped), Some(1));
        assert_eq!(count(Some(0), &capped), Some(1));
        assert_eq!(count(Some(4), &capped), Some(4));
        assert_eq!(count(Some(5), &capped), None);
        assert_eq!(count(Some(10), &unknown), Some(10));
        assert_eq!(count(Some(255), &unknown), None);
        assert_eq!(
            requested_image_count(Some(5), Some(&unknown), Some(&capped)).ok(),
            None
        );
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

    struct CountingImages {
        descriptor: llm_plugin::ProviderDescriptor,
        calls: AtomicUsize,
    }

    impl CountingImages {
        fn new() -> Self {
            Self {
                descriptor: llm_plugin::ProviderDescriptor {
                    id: llm_plugin::ProviderId::new("acme"),
                    version: "1".to_string(),
                    name: "Acme".to_string(),
                    capabilities: Default::default(),
                },
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl llm_plugin::ProviderPlugin for CountingImages {
        fn descriptor(&self) -> &llm_plugin::ProviderDescriptor {
            &self.descriptor
        }

        fn chat(&self) -> Option<&dyn llm_plugin::ChatProvider> {
            None
        }

        fn embeddings(&self) -> Option<&dyn llm_plugin::EmbeddingProvider> {
            None
        }

        fn images(&self) -> Option<&dyn llm_plugin::ImageProvider> {
            Some(self)
        }

        fn models(&self) -> Option<&dyn llm_plugin::ModelProvider> {
            None
        }
    }

    #[async_trait::async_trait]
    impl llm_plugin::ImageProvider for CountingImages {
        async fn generate(
            &self,
            _request: llm_plugin::ImageRequest,
        ) -> Result<llm_plugin::ImageResult, llm_plugin::ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(llm_plugin::ImageResult {
                images: Vec::new(),
                usage: None,
            })
        }
    }

    // Nothing listens on this port, so every query fails.
    async fn unreachable_database() -> sea_orm::DatabaseConnection {
        let mut options = sea_orm::ConnectOptions::new("postgres://nobody@127.0.0.1:1/none");
        options
            .connect_lazy(true)
            .acquire_timeout(std::time::Duration::from_millis(200))
            .sqlx_logging(false);
        sea_orm::Database::connect(options)
            .await
            .expect("lazy pool")
    }

    #[tokio::test]
    async fn an_edit_that_cannot_be_checked_never_reaches_the_provider() {
        let state = crate::state::AppState::for_tests(
            unreachable_database().await,
            crate::services::department_helpers::tests::security_test_settings(
                "postgres://unused".into(),
            ),
        );
        let edit = crate::services::message_helpers::tests::edit_in_progress(Uuid::new_v4());
        let provider = CountingImages::new();
        let generate = |edit| {
            generate_and_save(
                &state,
                Uuid::nil(),
                edit,
                &provider,
                "acme",
                "m",
                "a cat",
                &[],
                1,
            )
        };
        let failure = generate(Some(&edit)).await.err().expect("refused");
        assert!(failure.billed.is_none());
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        assert!(generate(None).await.is_ok());
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    }
}
