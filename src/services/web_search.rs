// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use llm_plugin::{ChatRequest, ToolChoice, ToolDefinition};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::dto::{
    chat_stream::{ChatStreamWebSearchResult, ChatStreamWebSearchResultItem},
    models::{ModelType, ProviderInfo},
};

pub const WEB_SEARCH_TOOL_NAME: &str = "web_search";
const MAX_RESULTS: usize = 8;
const MAX_SNIPPET_CHARS: usize = 400;
const MAX_QUERY_CHARS: usize = 400;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(10);

// Grengin's own web search for models without a built-in search tool. It queries the
// organisation's SearXNG instance (WEB_SEARCH_SEARXNG_URL), which admins run and trust, so
// private-network URLs are allowed.
#[derive(Clone, Debug)]
pub struct SearxngSearch {
    base: Url,
}

#[derive(Deserialize)]
struct SearxngResponse {
    #[serde(default)]
    results: Vec<SearxngResult>,
}

#[derive(Deserialize)]
struct SearxngResult {
    url: Option<String>,
    title: Option<String>,
    content: Option<String>,
    engine: Option<String>,
    #[serde(rename = "publishedDate")]
    published_date: Option<String>,
}

impl SearxngSearch {
    pub fn from_env() -> Option<Self> {
        Self::from_base_url(&std::env::var("WEB_SEARCH_SEARXNG_URL").ok()?)
    }

    fn from_base_url(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        // Url::join replaces the last path segment unless the base ends in '/'.
        let mut base = Url::parse(raw).ok()?;
        if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
            return None;
        }
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        base.set_query(None);
        base.set_fragment(None);
        Some(Self { base })
    }

    fn search_url(&self, query: &str) -> Url {
        let mut url = self
            .base
            .join("search")
            .unwrap_or_else(|_| self.base.clone());
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("format", "json")
            .append_pair("safesearch", "1");
        url
    }

    pub async fn search(
        &self,
        client: &reqwest::Client,
        query: &str,
    ) -> Result<ChatStreamWebSearchResult, String> {
        let response = client
            .get(self.search_url(query))
            .timeout(SEARCH_TIMEOUT)
            .send()
            .await
            .map_err(|error| format!("search request failed: {error}"))?;
        if !response.status().is_success() {
            return Err(format!("search returned {}", response.status()));
        }
        let body: SearxngResponse = response
            .json()
            .await
            .map_err(|error| format!("search response unreadable: {error}"))?;
        Ok(ChatStreamWebSearchResult {
            query: Some(query.to_string()),
            queries: None,
            results: result_items(body.results),
        })
    }
}

fn result_items(results: Vec<SearxngResult>) -> Vec<ChatStreamWebSearchResultItem> {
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
                source: result.engine,
                page_age: result.published_date,
                snippet: result
                    .content
                    .map(|content| truncate_chars(content.trim(), MAX_SNIPPET_CHARS))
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

// With Grengin's search configured, every chat model that can call tools can search in chat (with
// its own search or Grengin's), so the picker offers the web search toggle for it. Engines served
// through the Grengin gateway are not covered yet.
pub fn advertise_search(providers: &mut [ProviderInfo]) {
    if SearxngSearch::from_env().is_some() {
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
    (!query.is_empty()).then(|| truncate_chars(query, MAX_QUERY_CHARS))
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
    fn base_urls_are_normalised_and_unsafe_ones_refused() {
        let search = SearxngSearch::from_base_url("http://searx.internal:8080/sx?x=1#f").unwrap();
        assert_eq!(
            search.search_url("rust 1.91 release").as_str(),
            "http://searx.internal:8080/sx/search?q=rust+1.91+release&format=json&safesearch=1"
        );
        assert!(SearxngSearch::from_base_url("https://search.example.com/").is_some());
        for refused in [
            "",
            "   ",
            "ftp://search.example.com",
            "file:///etc/passwd",
            "not a url",
        ] {
            assert!(SearxngSearch::from_base_url(refused).is_none(), "{refused}");
        }
    }

    #[test]
    fn results_keep_web_links_trim_snippets_and_cap_the_count() {
        let body: SearxngResponse = serde_json::from_value(json!({
            "results": (0..12).map(|i| json!({
                "url": format!("https://example.com/{i}"),
                "title": format!(" Result {i} "),
                "content": "x".repeat(500),
                "engine": "duckduckgo",
                "publishedDate": "2026-11-30T00:00:00"
            })).chain([
                json!({"url": "javascript:alert(1)", "title": "bad"}),
                json!({"title": "no url"}),
            ]).collect::<Vec<_>>()
        }))
        .unwrap();
        let items = result_items(body.results);
        assert_eq!(items.len(), MAX_RESULTS);
        assert_eq!(items[0].title, "Result 0");
        assert_eq!(items[0].source.as_deref(), Some("duckduckgo"));
        assert_eq!(
            items[0].snippet.as_ref().unwrap().chars().count(),
            MAX_SNIPPET_CHARS + 1
        );
        assert!(items.iter().all(|item| item.url.starts_with("https://")));
    }

    #[test]
    fn untitled_results_fall_back_to_the_host() {
        let items = result_items(vec![SearxngResult {
            url: Some("https://docs.rs/tokio".into()),
            title: Some("  ".into()),
            content: None,
            engine: None,
            published_date: None,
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
    }
}
