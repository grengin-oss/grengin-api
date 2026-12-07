// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    dto::chat_stream::{ChatStreamWebSearchResult, ChatStreamWebSearchResultItem},
    services::provider_stream::{StreamWebSearchState, ToolInput},
};
use rust_decimal::prelude::{Decimal, FromPrimitive};
use serde_json::Value;

pub fn calculate_cost_decimal(
    input_tokens: i32,
    output_tokens: i32,
    input_rate: Option<f64>,
    output_rate: Option<f64>,
) -> Decimal {
    let input_rate = input_rate.unwrap_or(0.0);
    let output_rate = output_rate.unwrap_or(0.0);
    if input_rate == 0.0 && output_rate == 0.0 {
        return Decimal::from(0);
    }
    let cost =
        (input_tokens as f64 * input_rate + output_tokens as f64 * output_rate) / 1_000_000.0;
    Decimal::from_f64(cost).unwrap_or_else(|| Decimal::from(0))
}

pub fn to_chat_web_search_result(state: &StreamWebSearchState) -> ChatStreamWebSearchResult {
    ChatStreamWebSearchResult {
        query: state.query.clone(),
        queries: state.queries.clone(),
        results: state
            .results
            .iter()
            .map(|result| ChatStreamWebSearchResultItem {
                title: result.title.clone(),
                url: result.url.clone(),
                source: result.source.clone(),
                page_age: result.page_age.clone(),
                snippet: result.snippet.clone(),
            })
            .collect(),
    }
}

pub fn tool_input_to_value(input: Option<&ToolInput>) -> Value {
    match input {
        Some(ToolInput::Json(value)) => value.clone(),
        Some(ToolInput::Text(text)) => {
            serde_json::from_str::<Value>(text).unwrap_or(Value::String(text.clone()))
        }
        None => Value::Null,
    }
}
