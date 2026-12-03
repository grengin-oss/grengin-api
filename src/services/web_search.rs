// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use llm_plugin::{ChatRequest, ToolChoice, ToolDefinition};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    dto::{
        chat_stream::{
            ChatStreamToolResult, ChatStreamWebSearchResult, ChatStreamWebSearchResultItem,
            ChatToolKind,
        },
        models::{ModelType, ProviderInfo},
    },
    services::{
        grengin_grant::GrenginGrant, mcp_execution::cancellable_tool_call,
        provider_stream::ToolCall,
    },
    state::StreamCancel,
};

pub const WEB_SEARCH_TOOL_NAME: &str = "web_search";
const MAX_RESULTS: usize = 8;
const MAX_SNIPPET_CHARS: usize = 700;
const MAX_QUERY_CHARS: usize = 400;
const MAX_SEARCHES_PER_ROUND: usize = 3;

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    results: Vec<SearchResult>,
}

#[derive(Deserialize)]
struct SearchResult {
    url: Option<String>,
    title: Option<String>,
    snippet: Option<String>,
    source: Option<String>,
    published: Option<String>,
}

// Grengin's own web search for models without a built-in search tool. Registered instances
// (those with a Grengin identity) search through grengin-service, which holds the provider key.
fn available() -> bool {
    GrenginGrant::configured().is_ok()
}

// Models with their own search keep using it; Grengin's search covers chat models that can call
// tools. Engines served through the Grengin gateway are not covered yet.
pub fn offered(
    requested: bool,
    native: bool,
    model_supports_tools: bool,
    via_gateway: bool,
) -> bool {
    requested && !native && model_supports_tools && !via_gateway && available()
}

// One search a model asked for. Stop cancels it (None); calls past the per-round cap are refused
// so one step cannot fan out into many slow, rate-limited searches.
pub async fn run_call(
    query: Option<&str>,
    earlier_in_round: usize,
    cancel: &StreamCancel,
) -> Option<Result<ChatStreamWebSearchResult, String>> {
    if earlier_in_round >= MAX_SEARCHES_PER_ROUND {
        return Some(Err(format!(
            "at most {MAX_SEARCHES_PER_ROUND} searches per step; answer with the results you have"
        )));
    }
    let Some(query) = query else {
        return Some(Err("the search query is empty".to_string()));
    };
    let outcome = cancellable_tool_call(cancel, search(query)).await?;
    if let Err(error) = &outcome {
        eprintln!("grengin web search failed: {error}");
    }
    Some(outcome)
}

pub fn stream_result(
    call: &ToolCall,
    outcome: &Result<ChatStreamWebSearchResult, String>,
) -> ChatStreamToolResult {
    ChatStreamToolResult {
        mcp: None,
        tool_name: Some(call.tool_name.clone()),
        tool_id: call.tool_id.clone(),
        kind: Some(ChatToolKind::WebSearch),
        status: Some(if outcome.is_ok() { "success" } else { "error" }.to_string()),
        output: None,
        web_search: outcome.as_ref().ok().cloned(),
        summary: None,
    }
}

// The continuation still offers the tool, so on the last round the model is told to answer.
pub fn provider_result(
    call: &ToolCall,
    outcome: &Result<ChatStreamWebSearchResult, String>,
    last_round: bool,
) -> Option<llm_plugin::ToolResult> {
    let mut output = tool_output(outcome);
    if last_round && let Some(object) = output.as_object_mut() {
        object.insert(
            "note".to_string(),
            json!("No more searches are available for this reply; answer now with these results."),
        );
    }
    Some(llm_plugin::ToolResult {
        call_id: llm_plugin::ToolCallId::new(call.tool_id.clone()?),
        name: call.tool_name.clone(),
        output,
        is_error: outcome.is_err(),
    })
}

async fn search(query: &str) -> Result<ChatStreamWebSearchResult, String> {
    let grant = GrenginGrant::configured()
        .map_err(|_| "web search needs a registered Grengin instance".to_string())?;
    let bytes = grant.search_web(query).await?;
    let body: SearchResponse =
        serde_json::from_slice(&bytes).map_err(|_| "search response unreadable".to_string())?;
    Ok(ChatStreamWebSearchResult {
        query: Some(query.to_string()),
        queries: None,
        results: result_items(body.results),
    })
}

fn result_items(results: Vec<SearchResult>) -> Vec<ChatStreamWebSearchResultItem> {
    results
        .into_iter()
        .filter_map(|result| {
            let url = result.url?;
            let parsed = Url::parse(&url).ok()?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return None;
            }
            let title = result
                .title
                .map(|title| title.trim().to_string())
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| parsed.host_str().unwrap_or_default().to_string());
            Some(ChatStreamWebSearchResultItem {
                title,
                url,
                source: result.source,
                page_age: result.published,
                snippet: result
                    .snippet
                    .map(|snippet| truncate_chars(snippet.trim(), MAX_SNIPPET_CHARS))
                    .filter(|snippet| !snippet.is_empty()),
            })
        })
        .take(MAX_RESULTS)
        .collect()
}

fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

// On a registered instance, every chat model that can call tools can search in chat (with
// its own search or Grengin's), so the picker offers the web search toggle for it.
pub fn advertise_search(providers: &mut [ProviderInfo]) {
    if available() {
        mark_searchable(providers);
    }
}

fn mark_searchable(providers: &mut [ProviderInfo]) {
    for provider in providers
        .iter_mut()
        .filter(|provider| provider.key != "grengin")
    {
        for model in &mut provider.models {
            if model.model_type == ModelType::TextGenerator && model.supports_tools {
                model.supports_web_search = true;
            }
        }
    }
}

// Adds the search tool next to any connector tools; the model decides when to call it.
pub fn add_tool(request: &mut ChatRequest) {
    request.tools.push(ToolDefinition {
        name: WEB_SEARCH_TOOL_NAME.to_string(),
        description: Some(
            "Search the web for current information. Use it for recent events, facts you are \
             unsure of, or anything the user asks to look up. Cite the result URLs you rely on."
                .to_string(),
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query, in the language the answer should use."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        }),
    });
    request
        .tools
        .sort_by(|left, right| left.name.cmp(&right.name));
    if request.tool_choice.is_none() {
        request.tool_choice = Some(ToolChoice::Auto);
    }
}

pub fn query_from_arguments(arguments: &Value) -> Option<String> {
    let query = arguments.get("query")?.as_str()?.trim();
    // Cut without an ellipsis: the service refuses queries over MAX_QUERY_CHARS.
    (!query.is_empty()).then(|| query.chars().take(MAX_QUERY_CHARS).collect())
}

// What the model receives: the results as JSON, or the reason the search failed.
pub fn tool_output(result: &Result<ChatStreamWebSearchResult, String>) -> Value {
    match result {
        Ok(found) => json!({
            "query": found.query,
            "results": found.results.iter().map(|item| json!({
                "title": item.title,
                "url": item.url,
                "snippet": item.snippet,
                "published": item.page_age,
            })).collect::<Vec<_>>(),
        }),
        Err(error) => json!({ "error": error }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_keep_web_links_trim_snippets_and_cap_the_count() {
        let body: SearchResponse = serde_json::from_value(json!({
            "query": "q",
            "results": (0..12).map(|i| json!({
                "url": format!("https://example.com/{i}"),
                "title": format!(" Result {i} "),
                "snippet": "x".repeat(900),
                "source": "Example Finance",
                "published": "2026-11-30T00:00:00"
            })).chain([
                json!({"url": "javascript:alert(1)", "title": "bad"}),
                json!({"title": "no url"}),
            ]).collect::<Vec<_>>()
        }))
        .unwrap();
        let items = result_items(body.results);
        assert_eq!(items.len(), MAX_RESULTS);
        assert_eq!(items[0].title, "Result 0");
        assert_eq!(items[0].source.as_deref(), Some("Example Finance"));
        assert_eq!(items[0].page_age.as_deref(), Some("2026-11-30T00:00:00"));
        assert_eq!(
            items[0].snippet.as_ref().unwrap().chars().count(),
            MAX_SNIPPET_CHARS + 1
        );
        assert!(items.iter().all(|item| item.url.starts_with("https://")));
    }

    #[test]
    fn untitled_results_fall_back_to_the_host() {
        let items = result_items(vec![SearchResult {
            url: Some("https://docs.rs/tokio".into()),
            title: Some("  ".into()),
            snippet: None,
            source: None,
            published: None,
        }]);
        assert_eq!(items[0].title, "docs.rs");
        assert_eq!(items[0].snippet, None);
    }

    #[test]
    fn tool_capable_chat_models_are_offered_search_except_through_the_gateway() {
        let model = |key: &str, model_type: ModelType, tools: bool| crate::dto::models::ModelInfo {
            model_type,
            supports_tools: tools,
            supports_web_search: false,
            ..crate::services::models_cache::parse_text_model(
                &json!({"key": key, "name": key, "engine": "cerebras"}),
            )
            .unwrap()
        };
        let provider = |key: &str, models| ProviderInfo {
            key: key.into(),
            name: key.into(),
            icon: String::new(),
            icon_dark: String::new(),
            status: "enabled".into(),
            models,
        };
        let mut providers = vec![
            provider(
                "cerebras",
                vec![
                    model("chat", ModelType::TextGenerator, true),
                    model("no-tools", ModelType::TextGenerator, false),
                    model("image", ModelType::ImageGenerator, true),
                ],
            ),
            provider(
                "grengin",
                vec![model("routed", ModelType::TextGenerator, true)],
            ),
        ];
        mark_searchable(&mut providers);
        let searchable = |p: usize, m: usize| providers[p].models[m].supports_web_search;
        assert!(searchable(0, 0));
        assert!(!searchable(0, 1));
        assert!(!searchable(0, 2));
        assert!(!searchable(1, 0));
    }

    #[test]
    fn queries_come_from_the_tool_arguments() {
        assert_eq!(
            query_from_arguments(&json!({"query": "  grengin  "})).as_deref(),
            Some("grengin")
        );
        assert_eq!(query_from_arguments(&json!({"query": "  "})), None);
        let long = query_from_arguments(&json!({"query": "é".repeat(500)})).unwrap();
        assert_eq!(long.chars().count(), MAX_QUERY_CHARS);
        assert!(!long.ends_with('…'));
        assert_eq!(query_from_arguments(&json!({})), None);
    }

    #[test]
    fn the_model_gets_results_or_the_failure_reason() {
        let found = Ok(ChatStreamWebSearchResult {
            query: Some("q".into()),
            queries: None,
            results: vec![ChatStreamWebSearchResultItem {
                title: "T".into(),
                url: "https://e.com".into(),
                source: None,
                page_age: None,
                snippet: Some("s".into()),
            }],
        });
        let output = tool_output(&found);
        assert_eq!(output["results"][0]["url"], "https://e.com");
        let failed = tool_output(&Err("timeout".into()));
        assert_eq!(failed["error"], "timeout");
        let call = ToolCall {
            tool_name: WEB_SEARCH_TOOL_NAME.into(),
            tool_id: Some("call_1".into()),
            input: None,
            index: None,
            raw: None,
            web_search: None,
        };
        let last = provider_result(&call, &found, true).unwrap();
        assert!(last.output["note"].as_str().unwrap().contains("answer now"));
        assert!(!last.is_error);
        assert!(
            provider_result(&call, &found, false)
                .unwrap()
                .output
                .get("note")
                .is_none()
        );
        assert!(
            provider_result(
                &ToolCall {
                    tool_id: None,
                    ..call.clone()
                },
                &found,
                true
            )
            .is_none()
        );
        let streamed = stream_result(&call, &Err("down".into()));
        assert_eq!(streamed.status.as_deref(), Some("error"));
        assert!(matches!(streamed.kind, Some(ChatToolKind::WebSearch)));
    }
}
