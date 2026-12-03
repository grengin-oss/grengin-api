// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

// Replays provider-shaped usage events from grengin-list through each plugin's own stream rules
// and prices them like a chat turn, from both the plugin metadata and the catalog entry.

use std::{fs, path::PathBuf, str::FromStr};

use llm_plugin::{
    DecodedSseEvent, ModelId, ProviderCapabilities, ProviderEvent, ProviderManifestV1,
    ProviderModel, SseEventMapper,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::Value;

use crate::services::{
    chat_usage::{TurnEnd, TurnUsage},
    model_pricing::ModelPricing,
    models_cache::parse_text_model,
    provider_models::to_model_info,
};

#[derive(Deserialize)]
struct SpendCase {
    name: String,
    provider: String,
    model: String,
    events: Vec<Value>,
    expected: Expected,
}

#[derive(Deserialize)]
struct Expected {
    input: i32,
    #[serde(default)]
    cached_input: i32,
    #[serde(default)]
    cache_creation: i32,
    output: i32,
    // Left out for resellers whose synced prices move; their counts are still checked.
    cost: Option<String>,
}

fn catalog_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("GRENGIN_PROVIDER_CATALOG_DIR")
            .expect("set GRENGIN_PROVIDER_CATALOG_DIR to master-data/ai-providers"),
    )
}

fn read_json(path: PathBuf) -> Value {
    let bytes = fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn turn_usage(case: &SpendCase, manifest: &ProviderManifestV1) -> TurnUsage {
    let chat = manifest
        .operations
        .chat_stream
        .as_ref()
        .unwrap_or_else(|| panic!("{}: {} has no chat stream", case.name, case.provider));
    let mut mapper = SseEventMapper::new(chat.response.clone());
    let mut usage = TurnUsage::new(0);
    for event in &case.events {
        let decoded = DecodedSseEvent {
            event: None,
            data: event.to_string(),
            id: None,
        };
        let mapped = mapper
            .map(&decoded)
            .unwrap_or_else(|error| panic!("{}: {error}", case.name));
        for reported in mapped.into_iter().filter_map(|event| match event {
            ProviderEvent::Usage { usage } => Some(usage),
            _ => None,
        }) {
            usage.record(
                reported.input_tokens,
                reported.output_tokens,
                reported.total_tokens,
                reported.cached_input_tokens,
                reported.cache_creation_tokens,
            );
        }
    }
    usage
}

fn plugin_pricing(case: &SpendCase, manifest: &ProviderManifestV1) -> ModelPricing {
    let model = manifest
        .models
        .iter()
        .find(|model| model.id == case.model)
        .unwrap_or_else(|| panic!("{}: {} is not in the plugin", case.name, case.model));
    let info = to_model_info(
        &case.provider,
        ProviderModel {
            id: ModelId::new(model.id.clone()),
            name: model.name.clone(),
            model_type: model.model_type,
            capabilities: ProviderCapabilities::default(),
            metadata: model.metadata.clone(),
        },
    );
    ModelPricing::of(Some(&info))
}

fn catalog_pricing(case: &SpendCase) -> ModelPricing {
    let entries = read_json(
        catalog_dir()
            .join(&case.provider)
            .join("text_generators.json"),
    );
    let entry = entries
        .as_array()
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.get("key").and_then(Value::as_str) == Some(&case.model))
        })
        .unwrap_or_else(|| panic!("{}: {} is not in the catalog", case.name, case.model));
    let info = parse_text_model(entry).unwrap_or_else(|error| panic!("{}: {error}", case.name));
    ModelPricing::of(Some(&info))
}

#[test]
#[ignore = "requires GRENGIN_PROVIDER_CATALOG_DIR and GRENGIN_USAGE_SPEND_FIXTURES from grengin-list"]
fn catalog_usage_fixtures_are_charged_what_the_provider_bills() {
    let fixtures = std::env::var("GRENGIN_USAGE_SPEND_FIXTURES")
        .expect("set GRENGIN_USAGE_SPEND_FIXTURES to the grengin-list usage spend fixtures");
    let cases: Vec<SpendCase> =
        serde_json::from_value(read_json(PathBuf::from(fixtures))).expect("usage spend fixtures");
    assert!(!cases.is_empty(), "no usage spend fixtures");

    for case in &cases {
        let bytes = fs::read(catalog_dir().join(&case.provider).join("plugin.json"))
            .unwrap_or_else(|error| panic!("{}: {error}", case.name));
        let manifest = ProviderManifestV1::from_json(&bytes)
            .unwrap_or_else(|error| panic!("{}: {error}", case.name));
        let usage = turn_usage(case, &manifest);
        let totals = usage.totals();
        assert!(!totals.estimated, "{}: no usage was mapped", case.name);
        assert_eq!(
            (
                totals.input,
                totals.cached_input,
                totals.cache_creation,
                totals.output
            ),
            (
                case.expected.input,
                case.expected.cached_input,
                case.expected.cache_creation,
                case.expected.output
            ),
            "{}: (input, cached, cache writes, output)",
            case.name
        );

        let Some(expected) = &case.expected.cost else {
            continue;
        };
        let expected = Decimal::from_str(expected).expect("fixture cost");
        for (source, pricing) in [
            ("plugin", plugin_pricing(case, &manifest)),
            ("catalog", catalog_pricing(case)),
        ] {
            // Costs are summed in f64, so compare well below a billable fraction of a cent.
            let cost = usage.cost_as(TurnEnd::Completed, |round| pricing.cost(round));
            assert_eq!(
                cost.round_dp(10),
                expected,
                "{}: {source} pricing",
                case.name
            );
        }
    }
}
