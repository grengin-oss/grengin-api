// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    dto::models::{ModelInfo, PricingTier},
    services::chat_usage::UsageTotals,
};
use rust_decimal::Decimal;
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Rates {
    input: Option<f64>,
    output: Option<f64>,
    cached_input: Option<f64>,
    cache_creation: Option<f64>,
}

// Providers price a request by its own input size, so the tier is chosen per provider request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelPricing {
    base: Rates,
    tiers: Vec<PricingTier>,
}

impl ModelPricing {
    pub fn of(model: Option<&ModelInfo>) -> Self {
        model.map_or_else(Self::default, |model| Self {
            base: Rates {
                input: model.input_token_rate,
                output: model.output_token_rate,
                cached_input: model.cached_input_token_rate,
                cache_creation: model.cache_creation_token_rate,
            },
            tiers: model.pricing_tiers.clone(),
        })
    }

    pub fn flat(input: Option<f64>, output: Option<f64>) -> Self {
        Self {
            base: Rates {
                input,
                output,
                ..Rates::default()
            },
            tiers: Vec::new(),
        }
    }

    pub fn input_rate(&self) -> Option<f64> {
        self.base.input
    }

    pub fn ensure_input(&mut self, fallback: f64) {
        self.base.input = Some(self.base.input.unwrap_or(fallback));
    }

    pub fn without_output(&mut self) {
        self.base.output = Some(0.0);
        for tier in &mut self.tiers {
            tier.output_token_rate = Some(0.0);
        }
    }

    pub fn cost(&self, usage: &UsageTotals) -> Decimal {
        let rates = self.rates_for(usage.input);
        let tokens = |value: i32| u32::try_from(value).unwrap_or(0);
        let cached = tokens(usage.cached_input);
        let creation = tokens(usage.cache_creation);
        wallet_cost([
            (
                tokens(usage.input)
                    .saturating_sub(cached)
                    .saturating_sub(creation),
                rates.input,
            ),
            (cached, rates.cached_input.or(rates.input)),
            (creation, rates.cache_creation.or(rates.input)),
            (tokens(usage.output), rates.output),
        ])
    }

    pub fn input_output_cost(&self, input: i32, output: i32) -> Decimal {
        self.cost(&UsageTotals {
            input,
            output,
            ..UsageTotals::default()
        })
    }

    // A tier rate the catalog leaves out falls back to the base rate; budgets refuse such models.
    fn rates_for(&self, input_tokens: i32) -> Rates {
        let Some(tier) = self
            .tiers
            .iter()
            .filter(|tier| i64::from(input_tokens) > tier.above_input_tokens)
            .max_by_key(|tier| tier.above_input_tokens)
        else {
            return self.base;
        };
        Rates {
            input: tier.input_token_rate.or(self.base.input),
            output: tier.output_token_rate.or(self.base.output),
            cached_input: tier.cached_input_token_rate.or(tier.input_token_rate),
            cache_creation: tier.cache_creation_token_rate.or(tier.input_token_rate),
        }
    }
}

// No real request costs near $10M. A catalog typo stays recordable even summed over a long reply:
// usage_logs.cost_usd is NUMERIC(20, 10), under $10B per row.
const REQUEST_MAX_MICRODOLLARS: i64 = 10_000_000_000_000;

// The gateway wallet's arithmetic: whole microdollars per million tokens, each request rounded up.
pub fn wallet_cost<const N: usize>(parts: [(u32, Option<f64>); N]) -> Decimal {
    let numerator = parts.into_iter().fold(0u128, |total, (tokens, rate)| {
        total.saturating_add(u128::from(tokens).saturating_mul(microdollars_per_million(rate)))
    });
    let microdollars = i64::try_from(numerator.div_ceil(1_000_000)).unwrap_or(i64::MAX);
    Decimal::new(microdollars.min(REQUEST_MAX_MICRODOLLARS), 6)
}

fn microdollars_per_million(rate: Option<f64>) -> u128 {
    rate.filter(|rate| rate.is_finite() && *rate > 0.0)
        .map_or(0, |rate| (rate * 1_000_000.0).round() as u128)
}

pub fn tiers_valid(tiers: &[PricingTier], output_priced: bool) -> bool {
    let valid = |rate: f64| rate.is_finite() && rate >= 0.0;
    let ascending = tiers
        .windows(2)
        .all(|pair| pair[0].above_input_tokens < pair[1].above_input_tokens);
    ascending
        && tiers.iter().all(|tier| {
            tier.above_input_tokens > 0
                && tier.input_token_rate.is_some_and(valid)
                && (!output_priced || tier.output_token_rate.is_some_and(valid))
                && [
                    tier.output_token_rate,
                    tier.cached_input_token_rate,
                    tier.cache_creation_token_rate,
                ]
                .into_iter()
                .all(|rate| rate.is_none_or(valid))
        })
}

// Catalog `pricingPer1M.tiers`: snake_case keys, like the rest of pricingPer1M.
pub fn catalog_tiers(pricing: Option<&Value>) -> Vec<PricingTier> {
    parse_tiers(
        pricing.and_then(|pricing| pricing.get("tiers")),
        ["input", "output", "cached_input", "cached_input_creation"],
        "above_input_tokens",
    )
}

// Plugin model metadata `pricingTiers`: camelCase keys, like the other metadata rates.
pub fn plugin_tiers(metadata: &Value) -> Vec<PricingTier> {
    parse_tiers(
        metadata.get("pricingTiers"),
        [
            "inputTokenRate",
            "outputTokenRate",
            "cachedInputTokenRate",
            "cacheCreationTokenRate",
        ],
        "aboveInputTokens",
    )
}

// Malformed entries are kept with missing rates rather than dropped, so budgets refuse the model
// instead of silently pricing long requests at the base rate.
fn parse_tiers(value: Option<&Value>, keys: [&str; 4], threshold: &str) -> Vec<PricingTier> {
    let entries = match value {
        None | Some(Value::Null) => return Vec::new(),
        Some(Value::Array(entries)) => entries,
        // A tiers field of the wrong shape still means the model has long-context prices.
        Some(_) => {
            return vec![PricingTier {
                above_input_tokens: 0,
                input_token_rate: None,
                output_token_rate: None,
                cached_input_token_rate: None,
                cache_creation_token_rate: None,
            }];
        }
    };
    let rate = |entry: &Value, key: &str| entry.get(key).and_then(Value::as_f64);
    let mut tiers: Vec<PricingTier> = entries
        .iter()
        .map(|entry| PricingTier {
            above_input_tokens: entry.get(threshold).and_then(Value::as_i64).unwrap_or(0),
            input_token_rate: rate(entry, keys[0]),
            output_token_rate: rate(entry, keys[1]),
            cached_input_token_rate: rate(entry, keys[2]),
            cache_creation_token_rate: rate(entry, keys[3]),
        })
        .collect();
    tiers.sort_by_key(|tier| tier.above_input_tokens);
    tiers
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::str::FromStr;

    fn gpt_62_astra() -> ModelPricing {
        ModelPricing {
            base: Rates {
                input: Some(8.0),
                output: Some(40.0),
                cached_input: Some(0.4),
                cache_creation: Some(10.0),
            },
            tiers: catalog_tiers(Some(&json!({"tiers": [
                {"above_input_tokens": 272000, "input": 16.0, "output": 60.0, "cached_input": 0.8, "cached_input_creation": 20.0}
            ]}))),
        }
    }

    fn usage(input: i32, cached_input: i32, cache_creation: i32, output: i32) -> UsageTotals {
        UsageTotals {
            input,
            cached_input,
            cache_creation,
            output,
            ..UsageTotals::default()
        }
    }

    #[test]
    fn regular_cached_written_and_output_tokens_are_priced_separately() {
        let pricing = |cached_input, cache_creation| ModelPricing {
            base: Rates {
                input: Some(2.0),
                output: Some(8.0),
                cached_input,
                cache_creation,
            },
            tiers: Vec::new(),
        };
        let totals = usage(1_000, 300, 200, 100);
        assert_eq!(
            pricing(Some(0.2), Some(2.5)).cost(&totals),
            Decimal::from_str("0.00236").unwrap()
        );
        assert_eq!(
            pricing(None, None).cost(&totals),
            Decimal::from_str("0.0028").unwrap(),
            "missing cache rates fall back to the input rate"
        );
        assert_eq!(ModelPricing::default().cost(&totals), Decimal::ZERO);
        let cache_only = ModelPricing {
            base: Rates {
                input: Some(0.0),
                output: None,
                cached_input: Some(1.0),
                cache_creation: Some(5.0),
            },
            tiers: Vec::new(),
        };
        assert_eq!(
            cache_only.cost(&usage(1_000, 300, 200, 0)),
            Decimal::from_str("0.0013").unwrap()
        );
    }

    #[test]
    fn absurd_rates_cap_each_request_without_overflowing() {
        for rate in [1e30, f64::MAX, 1e9] {
            assert_eq!(
                wallet_cost([(u32::MAX, Some(rate)), (u32::MAX, Some(rate))]),
                Decimal::from(10_000_000)
            );
        }
        assert_eq!(
            wallet_cost([(2_000_000, Some(5_000_000.0))]),
            Decimal::from(10_000_000)
        );
        assert_eq!(
            wallet_cost([(1_000_000, Some(9_999_999.0))]),
            Decimal::from(9_999_999)
        );
    }

    #[test]
    fn each_request_rounds_up_to_a_whole_microdollar_like_the_wallet() {
        let pricing = ModelPricing::flat(Some(0.1), Some(0.5));
        assert_eq!(
            pricing.input_output_cost(1_234, 7),
            Decimal::from_str("0.000127").unwrap(),
            "123.4 + 3.5 microdollars"
        );
        assert_eq!(
            pricing.input_output_cost(1, 0),
            Decimal::from_str("0.000001").unwrap()
        );
        assert_eq!(pricing.input_output_cost(0, 0), Decimal::ZERO);
    }

    #[test]
    fn a_request_above_the_threshold_is_priced_at_the_long_context_rates() {
        let pricing = gpt_62_astra();
        assert_eq!(
            pricing.cost(&usage(300_000, 0, 0, 1_000)),
            Decimal::from_str("4.86").unwrap()
        );
        assert_eq!(
            pricing.cost(&usage(272_000, 0, 0, 1_000)),
            Decimal::from_str("2.216").unwrap()
        );
        assert_eq!(
            pricing.cost(&usage(300_000, 100_000, 50_000, 0)),
            Decimal::from_str("3.48").unwrap()
        );
    }

    #[test]
    fn the_highest_tier_below_the_input_wins_whatever_the_catalog_order() {
        let pricing = ModelPricing {
            base: Rates {
                input: Some(1.0),
                output: Some(1.0),
                ..Rates::default()
            },
            tiers: catalog_tiers(Some(&json!({"tiers": [
                {"above_input_tokens": 256000, "input": 3.0, "output": 3.0},
                {"above_input_tokens": 32000, "input": 2.0, "output": 2.0}
            ]}))),
        };
        assert_eq!(pricing.input_output_cost(1_000_000, 0), Decimal::from(3));
        assert_eq!(
            pricing.input_output_cost(100_000, 0),
            Decimal::from_str("0.2").unwrap()
        );
        assert_eq!(
            pricing.input_output_cost(32_000, 0),
            Decimal::from_str("0.032").unwrap()
        );
    }

    #[test]
    fn a_tier_without_cache_rates_charges_cache_tokens_at_its_input_rate() {
        let pricing = ModelPricing {
            base: Rates {
                input: Some(1.0),
                output: Some(1.0),
                cached_input: Some(0.1),
                cache_creation: None,
            },
            tiers: catalog_tiers(Some(&json!({"tiers": [
                {"above_input_tokens": 100, "input": 2.0, "output": 4.0}
            ]}))),
        };
        assert_eq!(
            pricing.cost(&usage(1_000_000, 500_000, 0, 0)),
            Decimal::from(2)
        );
    }

    #[test]
    fn plugin_metadata_and_catalog_tiers_parse_to_the_same_rates() {
        let catalog = catalog_tiers(Some(&json!({"tiers": [
            {"above_input_tokens": 200000, "input": 6.0, "output": 22.5, "cached_input": 0.6, "cached_input_creation": 7.5}
        ]})));
        let metadata = json!({"pricingTiers": [
            {"aboveInputTokens": 200000, "inputTokenRate": 6.0, "outputTokenRate": 22.5, "cachedInputTokenRate": 0.6, "cacheCreationTokenRate": 7.5}
        ]});
        assert_eq!(plugin_tiers(&metadata), catalog);
        assert!(tiers_valid(&catalog, true));
    }

    #[test]
    fn malformed_tiers_are_kept_so_budgets_can_refuse_them() {
        let missing_output = catalog_tiers(Some(&json!({"tiers": [
            {"above_input_tokens": 200000, "input": 6.0}
        ]})));
        assert!(!tiers_valid(&missing_output, true));
        assert!(tiers_valid(&missing_output, false));
        let no_threshold = catalog_tiers(Some(&json!({"tiers": [{"input": 6.0, "output": 1.0}]})));
        assert!(!tiers_valid(&no_threshold, true));
        let negative = catalog_tiers(Some(&json!({"tiers": [
            {"above_input_tokens": 10, "input": -1.0, "output": 1.0}
        ]})));
        assert!(!tiers_valid(&negative, true));
        let repeated = catalog_tiers(Some(&json!({"tiers": [
            {"above_input_tokens": 10, "input": 1.0, "output": 1.0},
            {"above_input_tokens": 10, "input": 2.0, "output": 2.0}
        ]})));
        assert!(!tiers_valid(&repeated, true));
        for shape in [json!("nope"), json!({"aboveInputTokens": 10}), json!(5)] {
            assert!(!tiers_valid(
                &catalog_tiers(Some(&json!({"tiers": shape.clone()}))),
                true
            ));
            assert!(!tiers_valid(
                &plugin_tiers(&json!({"pricingTiers": shape})),
                true
            ));
        }
        assert!(catalog_tiers(Some(&json!({"tiers": null}))).is_empty());
        assert!(plugin_tiers(&json!({})).is_empty());
    }

    #[test]
    fn background_charges_without_output_also_zero_the_tier_output() {
        let mut pricing = gpt_62_astra();
        pricing.without_output();
        assert_eq!(
            pricing.input_output_cost(300_000, 1_000),
            Decimal::from_str("4.8").unwrap()
        );
    }
}
