// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use futures_util::StreamExt;
use llm_plugin::{
    ChatMessage, ChatRequest, ChatRole, ContentPart, DeclarativeProvider, EmbeddingRequest,
    ImageRequest, ModelId, ProviderError, ProviderEvent, ProviderEventStream, ProviderManifestV1,
    ProviderModelType, ProviderPlugin, ProviderRuntimeConfig, ToolCallId, ToolChoice,
    ToolDefinition, ToolResult,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Mutex,
};

struct CapturedRequest {
    head: String,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// One scripted HTTP response. The body is written in `chunks`, separated by `gap`, so tests can
/// exercise how the runtime treats a stream that stays open across several reads.
struct MockResponse {
    status: String,
    content_type: String,
    chunks: Vec<Vec<u8>>,
    gap: Duration,
    keep_open: bool,
}

impl MockResponse {
    /// Answers with `body` split across two writes, which keeps every test exercising the
    /// incremental decode path rather than a single convenient chunk.
    fn new(status: &str, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        let body = body.into();
        let split = body.len() / 2;
        Self::chunked(
            status,
            content_type,
            vec![body[..split].to_vec(), body[split..].to_vec()],
            Duration::ZERO,
        )
    }

    fn json(status: &str, body: &Value) -> Self {
        Self::new(
            status,
            "application/json",
            serde_json::to_vec(body).unwrap(),
        )
    }

    fn chunked(status: &str, content_type: &str, chunks: Vec<Vec<u8>>, gap: Duration) -> Self {
        Self {
            status: status.to_string(),
            content_type: content_type.to_string(),
            chunks,
            gap,
            keep_open: false,
        }
    }

    fn keep_open(mut self) -> Self {
        self.keep_open = true;
        self
    }
}

type Requests = Arc<Mutex<Vec<CapturedRequest>>>;

/// Serves `responses` in order, one per accepted connection, recording every request received.
async fn serve(responses: Vec<MockResponse>) -> (String, Requests) {
    serve_on(TcpListener::bind("127.0.0.1:0").await.unwrap(), responses).await
}

async fn serve_on(listener: TcpListener, responses: Vec<MockResponse>) -> (String, Requests) {
    let address = listener.local_addr().unwrap();
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    tokio::spawn(async move {
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let header_end = loop {
                let mut buffer = [0_u8; 1024];
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0, "client closed before sending request headers");
                request.extend_from_slice(&buffer[..read]);
                if let Some(position) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                    break position + 4;
                }
            };
            let head = String::from_utf8(request[..header_end].to_vec()).unwrap();
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            while request.len() - header_end < content_length {
                let mut buffer = [0_u8; 1024];
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0, "client closed before sending request body");
                request.extend_from_slice(&buffer[..read]);
            }
            recorded.lock().await.push(CapturedRequest {
                head,
                body: request[header_end..header_end + content_length].to_vec(),
            });

            let length = response.chunks.iter().map(Vec::len).sum::<usize>();
            let framing = if response.keep_open {
                "Transfer-Encoding: chunked".to_string()
            } else {
                format!("Content-Length: {length}")
            };
            let response_head = format!(
                "HTTP/1.1 {}\r\nContent-Type: {}\r\n{framing}\r\nConnection: close\r\n\r\n",
                response.status, response.content_type
            );
            socket.write_all(response_head.as_bytes()).await.unwrap();
            for (index, chunk) in response.chunks.iter().enumerate() {
                if index > 0 && !response.gap.is_zero() {
                    tokio::time::sleep(response.gap).await;
                }
                if response.keep_open {
                    socket
                        .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                        .await
                        .unwrap();
                }
                socket.write_all(chunk).await.unwrap();
                if response.keep_open {
                    socket.write_all(b"\r\n").await.unwrap();
                }
                socket.flush().await.unwrap();
                tokio::task::yield_now().await;
            }
            if response.keep_open {
                for _ in 0..200 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if socket.write_all(b"3\r\n:\n\n\r\n").await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    (format!("http://{address}/v1/"), requests)
}

async fn serve_once(status: &str, content_type: &str, body: Vec<u8>) -> (String, Requests) {
    serve(vec![MockResponse::new(status, content_type, body)]).await
}

fn runtime(base_url: String) -> ProviderRuntimeConfig {
    ProviderRuntimeConfig {
        base_url_override: Some(base_url),
        credentials: BTreeMap::from([("api_key".to_string(), "super-secret".to_string())]),
        allow_insecure_http: true,
        allow_private_network: true,
        ..Default::default()
    }
}

fn manifest_value(base_url: &str, capabilities: Value, operations: Value) -> Value {
    json!({
        "manifestVersion": "1.0",
        "id": "mock-provider",
        "version": "1.0",
        "name": "Mock provider",
        "baseUrl": base_url,
        "credentials": [{"id": "api_key", "type": "secret", "required": true}],
        "capabilities": capabilities,
        "operations": operations
    })
}

fn manifest(base_url: &str, capabilities: Value, operations: Value) -> ProviderManifestV1 {
    let value = manifest_value(base_url, capabilities, operations);
    ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).unwrap()
}

fn stub_chat_operation() -> Value {
    json!({
        "method": "POST",
        "path": "chat",
        "bodyEncoding": "json",
        "body": {},
        "response": {
            "bodyEncoding": "sse",
            "eventDataEncoding": "json",
            "doneData": "[DONE]",
            "rules": [{
                "id": "completed",
                "when": {"pointer": "/done", "exists": true},
                "emit": "completed"
            }]
        }
    })
}

fn stub_embeddings_operation() -> Value {
    json!({
        "method": "POST",
        "path": "embeddings",
        "bodyEncoding": "json",
        "body": {},
        "response": {
            "bodyEncoding": "json",
            "itemsPointer": "/data",
            "vectorPointer": "/embedding"
        }
    })
}

fn provider(base_url: String, capabilities: Value, operations: Value) -> DeclarativeProvider {
    let manifest = manifest(&base_url, capabilities, operations);
    DeclarativeProvider::new(manifest, runtime(base_url)).unwrap()
}

fn chat_request(model: &str) -> ChatRequest {
    ChatRequest {
        model: ModelId::new(model),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            content: vec![ContentPart::Text {
                text: "hello".to_string(),
            }],
            tool_calls: Vec::new(),
            tool_result: None,
        }],
        temperature: None,
        max_tokens: None,
        tools: Vec::new(),
        tool_choice: None,
        web_search: false,
        options: Value::Null,
    }
}

fn embedding_request() -> EmbeddingRequest {
    EmbeddingRequest {
        model: ModelId::new("embed-1"),
        inputs: vec!["a".to_string()],
        dimensions: None,
        options: Value::Null,
    }
}

fn image_request(count: u8) -> ImageRequest {
    ImageRequest {
        model: ModelId::new("image-1"),
        prompt: "a test".to_string(),
        input_images: Vec::new(),
        count,
        size: None,
        quality: None,
        options: Value::Null,
    }
}

/// Unwraps the error from a stream that was expected to fail. `ProviderEventStream` is not
/// `Debug`, so `Result::unwrap_err` cannot be used directly.
fn stream_error(result: Result<ProviderEventStream, ProviderError>) -> ProviderError {
    match result {
        Ok(_) => panic!("expected the stream to fail"),
        Err(error) => error,
    }
}

/// Drains a chat stream, returning every event or the first error.
async fn collect_chat(provider: &DeclarativeProvider, model: &str) -> Vec<ProviderEvent> {
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request(model))
        .await
        .unwrap();
    let mut stream = session.stream().await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    events
}

#[tokio::test]
async fn sends_mapped_chat_request_and_decodes_sse() {
    let wire = concat!(
        "data: {\"delta\":\"hello\"}\n\n",
        "data: {\"delta\":\" world\"}\n\n",
        "data: [DONE]\n\n"
    );
    let (base_url, requests) = serve_once(
        "200 OK",
        "text/event-stream; charset=utf-8",
        wire.as_bytes().to_vec(),
    )
    .await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        json!({
            "chatStream": {
                "method": "POST",
                "path": "chat/${request.model}",
                "headers": {
                    "Authorization": {"secret": "api_key", "prefix": "Bearer "}
                },
                "query": {"stream": {"$literal": true}},
                "bodyEncoding": "json",
                "body": {
                    "model": {"$get": "request.model"},
                    "messages": {"$get": "request.messages"},
                    "stream": {"$literal": true}
                },
                "response": {
                    "bodyEncoding": "sse",
                    "eventDataEncoding": "json",
                    "doneData": "[DONE]",
                    "rules": [{"id": "text", "emit": "textDelta", "value": "/delta"}]
                }
            }
        }),
    );

    let events = collect_chat(&provider, "test model").await;
    let text = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(text, "hello world");
    assert!(matches!(
        events.last(),
        Some(ProviderEvent::Completed { .. })
    ));

    let requests = requests.lock().await;
    assert!(
        requests[0]
            .head
            .starts_with("POST /v1/chat/test%20model?stream=true HTTP/1.1"),
        "unexpected request head: {}",
        requests[0].head
    );
    assert!(
        requests[0]
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer super-secret")
    );
    assert_eq!(requests[0].json()["model"], "test model");
    assert!(!format!("{:?}", provider_config_for_debug()).contains("debug-secret"));
}

#[tokio::test]
async fn rejects_chat_stream_without_completion_event() {
    let (base_url, _) = serve_once(
        "200 OK",
        "text/event-stream",
        b"data: {\"delta\":\"partial\"}\n\n".to_vec(),
    )
    .await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        json!({
            "chatStream": {
                "method": "POST",
                "path": "chat",
                "bodyEncoding": "json",
                "body": {"messages": {"$get": "request.messages"}},
                "response": {
                    "bodyEncoding": "sse",
                    "eventDataEncoding": "json",
                    "doneData": "[DONE]",
                    "rules": [{"id": "text", "emit": "textDelta", "value": "/delta"}]
                }
            }
        }),
    );
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("chat-1"))
        .await
        .unwrap();
    let mut stream = session.stream().await.unwrap();
    assert!(matches!(
        stream.next().await.unwrap().unwrap(),
        ProviderEvent::TextDelta { .. }
    ));
    assert!(matches!(
        stream.next().await.unwrap().unwrap_err(),
        ProviderError::StreamEnded
    ));
}

fn provider_config_for_debug() -> ProviderRuntimeConfig {
    ProviderRuntimeConfig {
        credentials: BTreeMap::from([("api_key".to_string(), "debug-secret".to_string())]),
        ..Default::default()
    }
}

/// An OpenAI-compatible chat operation whose response spec matches the reference manifest.
fn openai_chat_operations(extra: Value) -> Value {
    let mut operation = json!({
        "method": "POST",
        "path": "chat/completions",
        "bodyEncoding": "json",
        "body": {
            "model": {"$get": "request.model"},
            "messages": {"$get": "request.messages"}
        },
        "response": {
            "bodyEncoding": "sse",
            "eventDataEncoding": "json",
            "doneData": "[DONE]",
            "rules": [
                {
                    "id": "text",
                    "when": {"pointer": "/choices/0/delta/content", "notNull": true},
                    "emit": "textDelta",
                    "value": "/choices/0/delta/content"
                },
                {
                    "id": "tool_start",
                    "forEach": "/choices/0/delta/tool_calls",
                    "when": {"pointer": "/id", "notNull": true},
                    "emit": "toolCallStart",
                    "fields": {"id": "/id", "name": "/function/name", "index": "/index"}
                },
                {
                    "id": "tool_arguments",
                    "forEach": "/choices/0/delta/tool_calls",
                    "when": {"pointer": "/function/arguments", "notNull": true},
                    "emit": "toolArgumentsDelta",
                    "fields": {"index": "/index", "fragment": "/function/arguments"}
                },
                {
                    "id": "completed",
                    "when": {"pointer": "/choices/0/finish_reason", "notNull": true},
                    "emit": "completed",
                    "fields": {"finishReason": "/choices/0/finish_reason"}
                }
            ]
        }
    });
    if let Value::Object(extra) = extra {
        operation.as_object_mut().unwrap().extend(extra);
    }
    json!({"chatStream": operation})
}

#[tokio::test]
async fn emits_one_completion_for_a_finish_reason_followed_by_done() {
    let wire = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (base_url, _) = serve_once("200 OK", "text/event-stream", wire.as_bytes().to_vec()).await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(Value::Null),
    );

    let events = collect_chat(&provider, "chat-1").await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ProviderEvent::Completed { .. }))
            .count(),
        1,
        "expected exactly one completion in {events:?}"
    );
}

#[tokio::test]
async fn final_marker_ends_an_open_http_body_without_reading_trailing_events() {
    let (base_url, _) = serve(vec![
        MockResponse::new(
            "200 OK",
            "text/event-stream",
            b"data: [DONE]\n\ndata: not-json\n\n".to_vec(),
        )
        .keep_open(),
    ])
    .await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(Value::Null),
    );
    let events = tokio::time::timeout(
        Duration::from_millis(750),
        collect_chat(&provider, "chat-1"),
    )
    .await
    .expect("a final protocol marker must not wait for EOF");
    assert!(matches!(
        events.as_slice(),
        [ProviderEvent::Completed { .. }]
    ));
}

#[tokio::test]
async fn bytes_after_the_final_marker_in_the_same_chunk_are_never_decoded() {
    let mut wire = b"data: [DONE]\n\ndata: ".to_vec();
    wire.extend_from_slice(b"\xff\n\n");
    let (base_url, _) = serve(vec![MockResponse::chunked(
        "200 OK",
        "text/event-stream",
        vec![wire],
        Duration::ZERO,
    )])
    .await;
    let provider = provider(
        base_url,
        json!({"chat":{"streaming":true}}),
        openai_chat_operations(Value::Null),
    );
    let events = collect_chat(&provider, "chat-1").await;
    assert!(matches!(
        events.as_slice(),
        [ProviderEvent::Completed { .. }]
    ));
}

#[tokio::test]
async fn late_usage_before_the_final_marker_is_preserved_once() {
    let (base_url, _) = serve(vec![
        MockResponse::chunked(
            "200 OK",
            "text/event-stream",
            vec![
                b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n".to_vec(),
                b"data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":3}}\n\n".to_vec(),
                b"data: [DONE]\n\n".to_vec(),
            ],
            Duration::from_millis(2200),
        )
        .keep_open(),
    ])
    .await;
    let mut operations = openai_chat_operations(json!({"timeoutMs": 6000}));
    operations["chatStream"]["response"]["rules"].as_array_mut().unwrap().push(json!({
        "id":"usage", "when":{"pointer":"/usage","exists":true}, "emit":"usage",
        "fields":{"inputTokens":"/usage/prompt_tokens","outputTokens":"/usage/completion_tokens"}
    }));
    let provider = provider(base_url, json!({"chat":{"streaming":true}}), operations);
    let events = tokio::time::timeout(Duration::from_secs(7), collect_chat(&provider, "chat-1"))
        .await
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, ProviderEvent::Completed { .. }))
            .count(),
        1
    );
    let usage: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            ProviderEvent::Usage { usage } => Some(usage),
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].input_tokens, Some(11));
    assert_eq!(usage[0].output_tokens, Some(3));
}

#[tokio::test]
async fn heartbeat_traffic_cannot_extend_the_post_completion_window() {
    for declared_marker in [false, true] {
        let (base_url, _) = serve(vec![
            MockResponse::new(
                "200 OK",
                "text/event-stream",
                b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n".to_vec(),
            )
            .keep_open(),
        ])
        .await;
        let mut operations = openai_chat_operations(json!({"timeoutMs": 2000}));
        if !declared_marker {
            operations["chatStream"]["response"]
                .as_object_mut()
                .unwrap()
                .remove("doneData");
        }
        let provider = provider(base_url, json!({"chat":{"streaming":true}}), operations);
        let started = tokio::time::Instant::now();
        let events =
            tokio::time::timeout(Duration::from_secs(4), collect_chat(&provider, "chat-1"))
                .await
                .expect("heartbeats reset the trailing-usage deadline");
        assert!(started.elapsed() >= Duration::from_millis(1900));
        assert!(matches!(
            events.as_slice(),
            [ProviderEvent::Completed { .. }]
        ));
    }
}

#[tokio::test]
async fn a_missing_done_marker_cannot_keep_a_finished_reply_open_for_the_request_timeout() {
    let (base, _) = serve(vec![
        MockResponse::new(
            "200 OK",
            "text/event-stream",
            b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n".to_vec(),
        )
        .keep_open(),
    ])
    .await;
    let provider = provider(
        base,
        json!({"chat":{"streaming":true}}),
        openai_chat_operations(json!({"timeoutMs":120000})),
    );
    let started = tokio::time::Instant::now();
    let events = tokio::time::timeout(Duration::from_secs(7), collect_chat(&provider, "chat-1"))
        .await
        .expect("the post-completion window must be capped independently of the request timeout");
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert!(matches!(
        events.as_slice(),
        [ProviderEvent::Completed { .. }]
    ));
}

#[tokio::test]
async fn malformed_trailing_usage_is_not_silently_accepted() {
    let (base_url, _) = serve_once(
        "200 OK",
        "text/event-stream",
        concat!(
            "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
            "data: not-json\n\n",
        )
        .as_bytes()
        .to_vec(),
    )
    .await;
    let provider = provider(
        base_url,
        json!({"chat":{"streaming":true}}),
        openai_chat_operations(Value::Null),
    );
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("chat-1"))
        .await
        .unwrap();
    let mut stream = session.stream().await.unwrap();
    assert!(matches!(
        stream.next().await,
        Some(Ok(ProviderEvent::Completed { .. }))
    ));
    assert!(matches!(
        stream.next().await,
        Some(Err(ProviderError::ResponseMapping(_)))
    ));
}

#[tokio::test]
async fn skips_the_null_content_that_accompanies_tool_call_chunks() {
    // Real OpenAI streams send `"content": null` alongside tool calls; reading a text delta out of
    // that null used to abort the whole stream.
    let wire = concat!(
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
    );
    let (base_url, _) = serve_once("200 OK", "text/event-stream", wire.as_bytes().to_vec()).await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(Value::Null),
    );

    let events = collect_chat(&provider, "chat-1").await;
    assert!(matches!(
        events.as_slice(),
        [
            ProviderEvent::TextDelta { text },
            ProviderEvent::Completed { .. }
        ] if text == "ok"
    ));
}

#[tokio::test]
async fn replays_tool_calls_and_results_on_continuation() {
    let first = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\"}}]}}]}\n\n",
        // The repeated id mirrors providers that echo it on every fragment.
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"arguments\":\"\\\"rust\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let second =
        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n";
    let (base_url, requests) = serve(vec![
        MockResponse::new("200 OK", "text/event-stream", first.as_bytes().to_vec()),
        MockResponse::new("200 OK", "text/event-stream", second.as_bytes().to_vec()),
    ])
    .await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true, "tools": true}}),
        openai_chat_operations(json!({"continuation": {"maxToolRounds": 2}})),
    );

    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("chat-1"))
        .await
        .unwrap();
    let mut stream = session.stream().await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    drop(stream);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ProviderEvent::ToolCallStart { .. }))
            .count(),
        1,
        "a repeated tool id must not restart the call: {events:?}"
    );

    let mut stream = session
        .continue_with_tools(vec![ToolResult {
            call_id: ToolCallId::new("call-1"),
            name: "lookup".to_string(),
            output: json!({"answer": 42}),
            is_error: false,
        }])
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }

    let requests = requests.lock().await;
    let replayed = requests[1].json();
    let messages = replayed["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "unexpected replay: {replayed}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["toolCalls"][0]["name"], "lookup");
    // Argument fragments are reassembled and parsed, not forwarded as a raw string.
    assert_eq!(messages[1]["toolCalls"][0]["arguments"]["q"], "rust");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["toolResult"]["callId"], "call-1");
}

#[tokio::test]
async fn a_forced_tool_is_not_forced_again_after_it_ran() {
    let call = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let answer =
        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n";
    let (base_url, requests) = serve(vec![
        MockResponse::new("200 OK", "text/event-stream", call.as_bytes().to_vec()),
        MockResponse::new("200 OK", "text/event-stream", answer.as_bytes().to_vec()),
    ])
    .await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true, "tools": true}}),
        openai_chat_operations(json!({
            "continuation": {"maxToolRounds": 3},
            "body": {
                "model": {"$get": "request.model"},
                "messages": {"$get": "request.messages"},
                "toolChoice": {"$get": "request.toolChoice"}
            }
        })),
    );
    let mut request = chat_request("chat-1");
    request.tools = vec![ToolDefinition {
        name: "lookup".to_string(),
        description: None,
        parameters: json!({"type": "object", "properties": {}}),
    }];
    request.tool_choice = Some(ToolChoice::Named("lookup".to_string()));
    let mut session = provider.chat().unwrap().start(request).await.unwrap();
    let mut stream = session.stream().await.unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    drop(stream);
    let mut stream = session
        .continue_with_tools(vec![ToolResult {
            call_id: ToolCallId::new("call-1"),
            name: "lookup".to_string(),
            output: json!({"answer": 42}),
            is_error: false,
        }])
        .await
        .unwrap();
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        if let ProviderEvent::TextDelta { text: delta } = event.unwrap() {
            text.push_str(&delta);
        }
    }
    assert_eq!(text, "done");
    let requests = requests.lock().await;
    assert_eq!(
        requests[0].json()["toolChoice"],
        json!({"type": "named", "name": "lookup"})
    );
    assert_eq!(requests[1].json()["toolChoice"], json!({"type": "auto"}));
}

#[tokio::test]
async fn replays_assistant_narration_alongside_the_tool_call_it_preceded() {
    let first = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Let me look that up.\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n"
    );
    let second =
        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n";
    let (base_url, requests) = serve(vec![
        MockResponse::new("200 OK", "text/event-stream", first.as_bytes().to_vec()),
        MockResponse::new("200 OK", "text/event-stream", second.as_bytes().to_vec()),
    ])
    .await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true, "tools": true}}),
        openai_chat_operations(Value::Null),
    );

    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("chat-1"))
        .await
        .unwrap();
    let mut stream = session.stream().await.unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    drop(stream);
    let mut stream = session
        .continue_with_tools(vec![ToolResult {
            call_id: ToolCallId::new("call-1"),
            name: "lookup".to_string(),
            output: json!("ok"),
            is_error: false,
        }])
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }

    let requests = requests.lock().await;
    let messages = requests[1].json();
    // Providers that validate history reject an assistant turn whose text was dropped, and the
    // model loses its own reasoning-in-prose if the narration disappears.
    assert_eq!(
        messages["messages"][1]["content"][0]["text"], "Let me look that up.",
        "narration missing from replayed turn: {messages}"
    );
    assert_eq!(messages["messages"][1]["toolCalls"][0]["id"], "call-1");
}

/// End-to-end web search over the real Anthropic reference manifest: a server-side search and a
/// client tool interleaved in one content-block index space, both streaming identical
/// `input_json_delta` payloads.
#[tokio::test]
async fn maps_interleaved_web_search_and_client_tool_blocks_from_one_stream() {
    let wire = concat!(
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_1\",\"name\":\"web_search\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"rust\\\"}\"}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"web_search_tool_result\",\"tool_use_id\":\"srvtoolu_1\",\"content\":[{\"type\":\"web_search_result\",\"title\":\"Releases\",\"url\":\"https://releases.rs/\",\"page_age\":\"June 2, 2026\",\"encrypted_content\":\"SECRETBLOB\"}]}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"lookup\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\\\"Paris\\\"}\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n"
    );
    let (base_url, _) = serve_once("200 OK", "text/event-stream", wire.as_bytes().to_vec()).await;
    let mut manifest: Value =
        serde_json::from_slice(include_bytes!("../examples/anthropic.provider.json")).unwrap();
    manifest["baseUrl"] = json!(&base_url);
    let manifest = ProviderManifestV1::from_json(&serde_json::to_vec(&manifest).unwrap()).unwrap();
    let provider = DeclarativeProvider::new(manifest, runtime(base_url)).unwrap();

    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("claude"))
        .await
        .unwrap();
    let mut stream = session.stream().await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }

    // The search reports as a server tool, never as something the caller must execute.
    assert!(matches!(
        events.first(),
        Some(ProviderEvent::ServerToolStart { name, .. }) if name == "web_search"
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::ServerToolQueryDelta { fragment, .. } if fragment.contains("rust")
    )));
    let results = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::ServerToolResult { results, .. } => Some(results),
            _ => None,
        })
        .expect("no grouped search result in {events:?}");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url, "https://releases.rs/");
    assert_eq!(results[0].title, "Releases");

    // The client tool in the same index space still arrives intact and executable.
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolCallStart { name, .. } if name == "lookup"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::ToolArgumentsDelta { id, fragment } if id.as_str() == "toolu_1" && fragment.contains("Paris")
    )));
    // Exactly one client tool call: the search block must not leak into the client tool space.
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ProviderEvent::ToolCallStart { .. }))
            .count(),
        1,
        "{events:?}"
    );
    // Provider-internal payloads stay out of the caller's events entirely.
    let encoded = serde_json::to_string(&events).unwrap();
    assert!(!encoded.contains("SECRETBLOB"), "{encoded}");
}

#[tokio::test]
async fn completes_a_long_stream_when_gaps_stay_within_the_operation_timeout() {
    // The operation timeout has to bound silence between chunks, not the whole exchange: a model
    // that talks for longer than `timeoutMs` in total must still finish.
    let chunks = vec![
        b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n".to_vec(),
        b"data: {\"choices\":[{\"delta\":{\"content\":\"b\"}}]}\n\n".to_vec(),
        b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_vec(),
    ];
    let (base_url, _) = serve(vec![MockResponse::chunked(
        "200 OK",
        "text/event-stream",
        chunks,
        Duration::from_millis(300),
    )])
    .await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(json!({"timeoutMs": 500})),
    );

    let events = collect_chat(&provider, "chat-1").await;
    let text = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(text, "ab");
    assert!(matches!(
        events.last(),
        Some(ProviderEvent::Completed { .. })
    ));
}

#[tokio::test]
async fn rejects_chat_responses_that_are_not_event_streams() {
    let (base_url, _) =
        serve_once("200 OK", "application/json", br#"{"text":"hi"}"#.to_vec()).await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(Value::Null),
    );
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("chat-1"))
        .await
        .unwrap();
    let error = stream_error(session.stream().await);
    assert!(
        error.to_string().contains("text/event-stream"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn accepts_sse_framing_when_the_provider_omits_content_type() {
    let wire = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    );
    let (base_url, _) = serve_once("200 OK", "", wire.as_bytes().to_vec()).await;
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(Value::Null),
    );

    let events = collect_chat(&provider, "chat-1").await;

    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::TextDelta { text } if text == "OK"
    )));
    assert!(matches!(
        events.last(),
        Some(ProviderEvent::Completed { .. })
    ));
}

#[tokio::test]
async fn rejects_operation_paths_that_climb_out_of_the_base_url() {
    // Nothing is served: the traversal must be refused before a connection is attempted.
    let base_url = "http://127.0.0.1:1/v1/".to_string();
    let provider = provider(
        base_url,
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(json!({"path": "${request.model}/completions"})),
    );
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request(".."))
        .await
        .unwrap();
    assert!(matches!(
        stream_error(session.stream().await),
        ProviderError::UrlNotAllowed(_)
    ));

    // A model id that stays inside the base path is still accepted (and fails on connect instead).
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("gpt-4.1"))
        .await
        .unwrap();
    assert!(matches!(
        stream_error(session.stream().await),
        ProviderError::Transport(_)
    ));
}

#[tokio::test]
async fn rejects_manifest_paths_with_percent_encoded_parent_segments() {
    for path in ["chat/%2e%2e/admin", "%2E%2E/admin", "../admin", "chat#frag"] {
        let value = manifest_value(
            "https://api.example.com/v1/",
            json!({"chat": {"streaming": true}}),
            openai_chat_operations(json!({"path": path})),
        );
        assert!(
            ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).is_err(),
            "{path} should be rejected"
        );
    }
}

#[tokio::test]
async fn rejects_manifests_whose_header_spec_has_an_unknown_field() {
    // A misspelled `prefix` silently sent a bare credential instead of `Bearer <key>`.
    let value = manifest_value(
        "https://api.example.com/v1/",
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(json!({
            "headers": {"Authorization": {"secret": "api_key", "prefx": "Bearer "}}
        })),
    );
    assert!(ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).is_err());

    let value = manifest_value(
        "https://api.example.com/v1/",
        json!({"chat": {"streaming": true}}),
        openai_chat_operations(json!({
            "headers": {"Authorization": {"secret": "api_key", "prefix": "Bearer "}}
        })),
    );
    ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).unwrap();
}

#[tokio::test]
async fn decodes_and_orders_embedding_vectors() {
    let response = json!({
        "data": [
            {"index": 1, "embedding": [3.0, 4.0]},
            {"index": 0, "embedding": [1.0, 2.0]}
        ],
        "usage": {
            "input_tokens": 12,
            "output_tokens": 7,
            "total_tokens": 19,
            "cached_input_tokens": 5,
            "cache_creation_tokens": 3
        }
    });
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let provider = provider(
        base_url,
        json!({"embeddings": true}),
        json!({
            "embeddings": {
                "method": "POST",
                "path": "embeddings",
                "bodyEncoding": "json",
                "body": {
                    "model": {"$get": "request.model"},
                    "input": {"$get": "request.inputs"}
                },
                "response": {
                    "bodyEncoding": "json",
                    "itemsPointer": "/data",
                    "vectorPointer": "/embedding",
                    "indexPointer": "/index",
                    "usage": {
                        "inputTokens": "/usage/input_tokens",
                        "outputTokens": "/usage/output_tokens",
                        "totalTokens": "/usage/total_tokens",
                        "cachedInputTokens": "/usage/cached_input_tokens",
                        "cacheCreationTokens": "/usage/cache_creation_tokens",
                        "inputTokensIncludeCached": false,
                        "inputTokensIncludeCacheCreation": false
                    }
                }
            }
        }),
    );

    let result = provider
        .embeddings()
        .unwrap()
        .embed(EmbeddingRequest {
            inputs: vec!["a".to_string(), "b".to_string()],
            ..embedding_request()
        })
        .await
        .unwrap();
    assert_eq!(result.vectors, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
    let usage = result.usage.unwrap();
    assert_eq!(usage.input_tokens, Some(20));
    assert_eq!(usage.output_tokens, Some(7));
    assert_eq!(usage.total_tokens, Some(27));
    assert_eq!(usage.cached_input_tokens, Some(5));
    assert_eq!(usage.cache_creation_tokens, Some(3));
}

#[tokio::test]
async fn reaches_an_ipv6_literal_provider_only_with_private_network_approval() {
    let Ok(listener) = TcpListener::bind("[::1]:0").await else {
        eprintln!("skipped: this host has no IPv6 loopback");
        return;
    };
    let response = json!({"data": [{"embedding": [1.0]}]});
    let (base_url, _) = serve_on(listener, vec![MockResponse::json("200 OK", &response)]).await;
    assert!(base_url.starts_with("http://[::1]:"), "{base_url}");
    let operations = json!({"embeddings": stub_embeddings_operation()});

    let approved = provider(
        base_url.clone(),
        json!({"embeddings": true}),
        operations.clone(),
    );
    let result = approved
        .embeddings()
        .unwrap()
        .embed(embedding_request())
        .await
        .unwrap();
    assert_eq!(result.vectors, vec![vec![1.0]]);

    let unapproved = ProviderRuntimeConfig {
        allow_private_network: false,
        ..runtime(base_url.clone())
    };
    assert!(
        DeclarativeProvider::new(
            manifest(&base_url, json!({"embeddings": true}), operations),
            unapproved
        )
        .is_err()
    );
}

#[tokio::test]
async fn sends_query_parameters_and_form_encoded_bodies() {
    let response = json!({"data": [{"embedding": [1.0]}]});
    let (base_url, requests) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let provider = provider(
        base_url,
        json!({"embeddings": true}),
        json!({
            "embeddings": {
                "method": "POST",
                "path": "embeddings",
                "query": {"tags": {"$literal": ["a", "b"]}, "limit": {"$literal": 5}},
                "bodyEncoding": "form",
                "body": {"model": {"$get": "request.model"}, "absent": {"$omitIfNull": {"$get": "request.dimensions"}}},
                "response": {"itemsPointer": "/data", "vectorPointer": "/embedding"}
            }
        }),
    );

    provider
        .embeddings()
        .unwrap()
        .embed(embedding_request())
        .await
        .unwrap();

    let requests = requests.lock().await;
    assert!(
        requests[0]
            .head
            .starts_with("POST /v1/embeddings?limit=5&tags=a&tags=b HTTP/1.1"),
        "unexpected request head: {}",
        requests[0].head
    );
    assert!(
        requests[0]
            .head
            .to_ascii_lowercase()
            .contains("content-type: application/x-www-form-urlencoded")
    );
    assert_eq!(String::from_utf8_lossy(&requests[0].body), "model=embed-1");
}

#[tokio::test]
async fn treats_the_operator_response_limit_as_a_ceiling_a_manifest_cannot_raise() {
    let response = json!({"data": [{"embedding": [1.0]}], "padding": "x".repeat(4096)});
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let manifest = manifest(
        &base_url,
        json!({"embeddings": true}),
        json!({
            "embeddings": {
                "method": "POST",
                "path": "embeddings",
                // A manifest asking for far more than the operator allows must not win.
                "maxResponseBytes": 64 * 1024 * 1024,
                "bodyEncoding": "json",
                "body": {"input": {"$get": "request.inputs"}},
                "response": {"itemsPointer": "/data", "vectorPointer": "/embedding"}
            }
        }),
    );
    let provider = DeclarativeProvider::new(
        manifest,
        ProviderRuntimeConfig {
            max_response_bytes: 512,
            ..runtime(base_url)
        },
    )
    .unwrap();
    assert!(matches!(
        provider
            .embeddings()
            .unwrap()
            .embed(embedding_request())
            .await
            .unwrap_err(),
        ProviderError::ResponseTooLarge
    ));
}

#[tokio::test]
async fn treats_the_operator_timeout_as_a_ceiling_a_manifest_cannot_raise() {
    let (base_url, _) = serve(vec![MockResponse::chunked(
        "200 OK",
        "application/json",
        vec![b"{\"data\":".to_vec(), b"[]}".to_vec()],
        Duration::from_millis(1500),
    )])
    .await;
    let manifest = manifest(
        &base_url,
        json!({"embeddings": true}),
        json!({
            "embeddings": {
                "method": "POST",
                "path": "embeddings",
                "timeoutMs": 600000,
                "bodyEncoding": "json",
                "body": {"input": {"$get": "request.inputs"}},
                "response": {"itemsPointer": "/data", "vectorPointer": "/embedding"}
            }
        }),
    );
    let provider = DeclarativeProvider::new(
        manifest,
        ProviderRuntimeConfig {
            default_timeout_ms: 300,
            ..runtime(base_url)
        },
    )
    .unwrap();
    let error = provider
        .embeddings()
        .unwrap()
        .embed(embedding_request())
        .await
        .unwrap_err();
    assert!(
        matches!(error, ProviderError::Transport(_)),
        "expected the operator ceiling to time out the request, got {error}"
    );
    assert!(error.is_retryable(), "a timeout is worth retrying");
}

#[tokio::test]
async fn rejects_a_manifest_whose_configuration_schema_is_itself_invalid() {
    // The failure has to surface when the manifest is submitted, not on first provider use.
    let value = json!({
        "manifestVersion": "1.0",
        "id": "broken-schema",
        "version": "1.0",
        "name": "Broken schema",
        "baseUrl": "https://api.example.com/v1/",
        "capabilities": {},
        "configurationSchema": {"type": "not-a-json-schema-type"},
        "operations": {}
    });
    let error = ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).unwrap_err();
    assert!(
        matches!(error, ProviderError::InvalidManifest(_)),
        "unexpected error: {error}"
    );
    assert!(error.to_string().contains("configurationSchema"), "{error}");
    assert!(error.is_configuration_fault());
}

#[tokio::test]
async fn enforces_the_operation_response_size_limit() {
    let response = json!({"data": [{"embedding": [1.0]}], "padding": "x".repeat(256)});
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let provider = provider(
        base_url,
        json!({"embeddings": true}),
        json!({
            "embeddings": {
                "method": "POST",
                "path": "embeddings",
                "maxResponseBytes": 32,
                "bodyEncoding": "json",
                "body": {"input": {"$get": "request.inputs"}},
                "response": {"itemsPointer": "/data", "vectorPointer": "/embedding"}
            }
        }),
    );
    assert!(matches!(
        provider
            .embeddings()
            .unwrap()
            .embed(embedding_request())
            .await
            .unwrap_err(),
        ProviderError::ResponseTooLarge
    ));
}

#[tokio::test]
async fn accepts_direct_binary_image_responses() {
    let (base_url, _) = serve_once("200 OK", "image/webp", vec![1, 2, 3, 4]).await;
    let provider = provider(
        base_url,
        json!({"imageGeneration": true}),
        json!({
            "imageGeneration": {
                "method": "POST",
                "path": "images",
                "bodyEncoding": "json",
                "body": {"prompt": {"$get": "request.prompt"}},
                "response": {"bodyEncoding": "binary"}
            }
        }),
    );

    let result = provider
        .images()
        .unwrap()
        .generate(image_request(1))
        .await
        .unwrap();
    assert_eq!(result.images[0].bytes, vec![1, 2, 3, 4]);
    assert_eq!(result.images[0].media_type, "image/webp");
}

fn json_image_operations() -> Value {
    json!({
        "imageGeneration": {
            "method": "POST",
            "path": "images",
            "bodyEncoding": "json",
            "body": {"prompt": {"$get": "request.prompt"}, "n": {"$get": "request.count"}},
            "response": {
                "bodyEncoding": "json",
                "imagesPointer": "/data",
                "base64Pointer": "/b64_json",
                "mediaTypePointer": "/media_type",
                "defaultMediaType": "image/png"
            }
        }
    })
}

#[tokio::test]
async fn decodes_base64_images_and_enforces_the_requested_count() {
    let response =
        json!({"data": [{"b64_json": "AQID"}, {"b64_json": "BAUG", "media_type": "image/webp"}]});
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let provider = provider(
        base_url,
        json!({"imageGeneration": true}),
        json_image_operations(),
    );

    let result = provider
        .images()
        .unwrap()
        .generate(image_request(2))
        .await
        .unwrap();
    assert_eq!(result.images[0].bytes, vec![1, 2, 3]);
    assert_eq!(result.images[0].media_type, "image/png");
    assert_eq!(result.images[1].bytes, vec![4, 5, 6]);
    assert_eq!(result.images[1].media_type, "image/webp");
}

#[tokio::test]
async fn ignores_non_image_parts_in_mixed_provider_responses() {
    let response = json!({
        "candidates": [{
            "content": {
                "parts": [
                    {"text": "Here is the generated image."},
                    {"inlineData": {"data": "AQID", "mimeType": "image/png"}}
                ]
            }
        }],
        "usageMetadata": {
            "promptTokenCount": 7,
            "candidatesTokenCount": 11,
            "totalTokenCount": 18
        }
    });
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let provider = provider(
        base_url,
        json!({"imageGeneration": true}),
        json!({
            "imageGeneration": {
                "method": "POST",
                "path": "models/${request.model}:generateContent",
                "bodyEncoding": "json",
                "body": {"prompt": {"$get": "request.prompt"}},
                "response": {
                    "bodyEncoding": "json",
                    "imagesPointer": "/candidates/0/content/parts",
                    "base64Pointer": "/inlineData/data",
                    "mediaTypePointer": "/inlineData/mimeType",
                    "usage": {
                        "inputTokens": "/usageMetadata/promptTokenCount",
                        "outputTokens": "/usageMetadata/candidatesTokenCount",
                        "totalTokens": "/usageMetadata/totalTokenCount"
                    }
                }
            }
        }),
    );

    let result = provider
        .images()
        .unwrap()
        .generate(image_request(1))
        .await
        .unwrap();
    assert_eq!(result.images[0].bytes, vec![1, 2, 3]);
    assert_eq!(result.images[0].media_type, "image/png");
    let usage = result.usage.unwrap();
    assert_eq!(usage.input_tokens, Some(7));
    assert_eq!(usage.output_tokens, Some(11));
    assert_eq!(usage.total_tokens, Some(18));
}

#[tokio::test]
async fn a_billed_image_response_without_images_still_reports_its_usage() {
    let operations = |usage: Value| {
        json!({
            "imageGeneration": {
                "method": "POST",
                "path": "models/${request.model}:generateContent",
                "bodyEncoding": "json",
                "body": {"prompt": {"$get": "request.prompt"}},
                "response": {
                    "bodyEncoding": "json",
                    "imagesPointer": "/candidates/0/content/parts",
                    "base64Pointer": "/inlineData/data",
                    "mediaTypePointer": "/inlineData/mimeType",
                    "usage": usage
                }
            }
        })
    };
    let declined = json!({
        "candidates": [{"content": {"parts": [{"text": "I can't draw that."}]}}],
        "usageMetadata": {"promptTokenCount": 300, "candidatesTokenCount": 50, "thoughtsTokenCount": 400}
    });
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &declined)]).await;
    let billed = provider(
        base_url,
        json!({"imageGeneration": true}),
        operations(json!({
            "inputTokens": "/usageMetadata/promptTokenCount",
            "outputTokens": "/usageMetadata/candidatesTokenCount",
            "reasoningOutputTokens": "/usageMetadata/thoughtsTokenCount"
        })),
    );
    let error = billed
        .images()
        .unwrap()
        .generate(image_request(1))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no images"), "{error}");
    assert!(!error.is_retryable());
    let usage = error
        .billed_usage()
        .expect("the provider billed the request");
    assert_eq!(usage.input_tokens, Some(300));
    assert_eq!(usage.output_tokens, Some(450));

    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &declined)]).await;
    let unmapped = provider(
        base_url,
        json!({"imageGeneration": true}),
        operations(json!({})),
    );
    let error = unmapped
        .images()
        .unwrap()
        .generate(image_request(1))
        .await
        .unwrap_err();
    assert!(error.billed_usage().is_none(), "no usage was reported");
}

#[tokio::test]
async fn rejects_image_counts_the_provider_did_not_honour() {
    let response = json!({"data": [{"b64_json": "AQID"}]});
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let provider = provider(
        base_url,
        json!({"imageGeneration": true}),
        json_image_operations(),
    );
    assert!(
        provider
            .images()
            .unwrap()
            .generate(image_request(3))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn rejects_more_images_than_requested_among_text_parts() {
    let response = json!({"data": [
        {"text": "caption"},
        {"b64_json": "AQID"},
        {"text": "another caption"},
        {"b64_json": "BAUG"},
        {"b64_json": "BwgJ"}
    ]});
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let provider = provider(
        base_url,
        json!({"imageGeneration": true}),
        json_image_operations(),
    );
    let error = provider
        .images()
        .unwrap()
        .generate(image_request(2))
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("more than the 2 requested images"),
        "{error}"
    );
}

#[tokio::test]
async fn rejects_image_requests_that_ask_for_no_images() {
    // Nothing is served: a zero count is refused before the request goes out.
    let provider = provider(
        "http://127.0.0.1:1/v1/".to_string(),
        json!({"imageGeneration": true}),
        json_image_operations(),
    );
    assert!(matches!(
        provider
            .images()
            .unwrap()
            .generate(image_request(0))
            .await
            .unwrap_err(),
        ProviderError::Configuration(_)
    ));
}

#[tokio::test]
async fn uploads_multipart_bodies_with_decoded_file_parts() {
    let (base_url, requests) = serve_once("200 OK", "image/png", vec![9, 9]).await;
    let provider = provider(
        base_url,
        json!({"imageGeneration": true}),
        json!({
            "imageGeneration": {
                "method": "POST",
                "path": "images/edits",
                "bodyEncoding": "multipart",
                "body": {
                    "prompt": {"$get": "request.prompt"},
                    "image": {
                        "data": {"$get": "/request/inputImages/0/data"},
                        "filename": {"$literal": "input.png"},
                        "mediaType": {"$literal": "image/png"}
                    }
                },
                "response": {"bodyEncoding": "binary"}
            }
        }),
    );

    provider
        .images()
        .unwrap()
        .generate(ImageRequest {
            input_images: vec![llm_plugin::InputImage {
                data: "AQID".to_string(),
                media_type: "image/png".to_string(),
                filename: None,
            }],
            ..image_request(1)
        })
        .await
        .unwrap();

    let requests = requests.lock().await;
    assert!(
        requests[0]
            .head
            .to_ascii_lowercase()
            .contains("content-type: multipart/form-data; boundary=")
    );
    let body = requests[0].body.clone();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("name=\"prompt\""), "{text}");
    assert!(text.contains("filename=\"input.png\""), "{text}");
    // The base64 payload is decoded into raw bytes rather than forwarded as text.
    assert!(
        body.windows(3).any(|window| window == [1, 2, 3]),
        "decoded image bytes missing from {text}"
    );
    assert!(!text.contains("AQID"), "{text}");
}

#[tokio::test]
async fn selects_image_edit_and_repeats_multipart_file_fields() {
    let (base_url, requests) = serve_once("200 OK", "image/png", vec![9, 8, 7]).await;
    let provider = provider(
        base_url,
        json!({"imageGeneration": true}),
        json!({
            "imageGeneration": {
                "method": "POST",
                "path": "must-not-run",
                "bodyEncoding": "json",
                "body": {"prompt": {"$get": "request.prompt"}},
                "response": {"bodyEncoding": "binary"}
            },
            "imageEdit": {
                "method": "POST",
                "path": "images/edits",
                "bodyEncoding": "multipart",
                "body": {
                    "n": {"$get": "request.count"},
                    "image[]": [
                        {
                            "data": {"$get": "/request/inputImages/0/data"},
                            "filename": {"$literal": "first.png"},
                            "mediaType": {"$literal": "image/png"}
                        },
                        {
                            "data": {"$get": "/request/inputImages/1/data"},
                            "filename": {"$literal": "second.webp"},
                            "mediaType": {"$literal": "image/webp"}
                        }
                    ]
                },
                "response": {"bodyEncoding": "binary"}
            }
        }),
    );

    let result = provider
        .images()
        .unwrap()
        .generate(ImageRequest {
            input_images: vec![
                llm_plugin::InputImage {
                    data: "AQID".to_string(),
                    media_type: "image/png".to_string(),
                    filename: Some("first.png".to_string()),
                },
                llm_plugin::InputImage {
                    data: "BAUG".to_string(),
                    media_type: "image/webp".to_string(),
                    filename: Some("second.webp".to_string()),
                },
            ],
            ..image_request(1)
        })
        .await
        .unwrap();
    assert_eq!(result.images[0].bytes, vec![9, 8, 7]);

    let requests = requests.lock().await;
    assert!(requests[0].head.starts_with("POST /v1/images/edits "));
    let body = String::from_utf8_lossy(&requests[0].body);
    assert_eq!(body.matches("name=\"image[]\"").count(), 2, "{body}");
    assert!(body.contains("filename=\"first.png\""), "{body}");
    assert!(body.contains("filename=\"second.webp\""), "{body}");
    assert!(body.contains("name=\"n\""), "{body}");
}

#[tokio::test]
async fn lists_models_from_a_static_manifest_without_an_endpoint() {
    let value = json!({
        "manifestVersion": "1.0",
        "id": "static-models",
        "version": "1.0",
        "name": "Static models",
        "baseUrl": "https://api.example.com/v1/",
        "capabilities": {
            "modelListing": true,
            "embeddings": true,
            "chat": {"streaming": true}
        },
        "models": [
            {
                "id": "model-a",
                "name": "Model A",
                "modelType": "text_embedder",
                "capabilities": {"embeddings": true}
            },
            {
                "id": "model-b",
                "name": "Model B",
                "modelType": "text_generator",
                "capabilities": {"chat": {"streaming": true}}
            }
        ],
        "operations": {
            "chatStream": stub_chat_operation(),
            "embeddings": stub_embeddings_operation()
        }
    });
    let manifest = ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).unwrap();
    let provider = DeclarativeProvider::new(manifest, ProviderRuntimeConfig::default()).unwrap();

    assert!(provider.descriptor().capabilities.model_listing);
    let models = provider.models().unwrap().list_models().await.unwrap();
    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["model-a", "model-b"]
    );
    assert_eq!(models[0].model_type, ProviderModelType::TextEmbedder);
    assert_eq!(models[1].model_type, ProviderModelType::TextGenerator);
}

#[tokio::test]
async fn decodes_model_listings_from_the_provider() {
    let response = json!({"data": [{"id": "gpt-4.1", "display": "GPT 4.1"}, {"id": "o3"}]});
    let (base_url, requests) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let mut operations = json!({
        "listModels": {
            "method": "GET",
            "path": "models",
            "headers": {"Authorization": {"secret": "api_key", "prefix": "Bearer "}},
            "bodyEncoding": "none",
            "response": {
                "modelsPointer": "/data",
                "idPointer": "/id",
                "namePointer": "/display",
                "defaultModelType": "text_generator",
                "defaultCapabilities": {"chat": {"streaming": true}}
            }
        }
    });
    operations["chatStream"] = stub_chat_operation();
    let provider = provider(
        base_url,
        json!({"modelListing": true, "chat": {"streaming": true}}),
        operations,
    );

    let models = provider.models().unwrap().list_models().await.unwrap();
    assert_eq!(models[0].id.as_str(), "gpt-4.1");
    assert_eq!(models[0].name, "GPT 4.1");
    // Without a name pointer match the id doubles as the display name.
    assert_eq!(models[1].name, "o3");

    let requests = requests.lock().await;
    assert!(requests[0].head.starts_with("GET /v1/models HTTP/1.1"));
    assert_eq!(requests[0].body, Vec::<u8>::new());
}

#[tokio::test]
async fn maps_and_enriches_all_canonical_model_types() {
    let response = json!({
        "data": [
            {
                "id": "chat-1",
                "display": "Provider chat name",
                "kind": "text_generator",
                "capabilities": {"chat": {"streaming": true, "tools": false, "vision": false, "reasoning": false}},
                "metadata": {"inputTokenRate": 99.0, "providerField": "kept"}
            },
            {
                "id": "embed-1",
                "display": "Embedding 1",
                "kind": "text_embedder",
                "capabilities": {"embeddings": true},
                "metadata": {"inputTokenRate": 0.02, "dimensions": 1536}
            },
            {
                "id": "image-1",
                "display": "Provider image name",
                "kind": "image_generator",
                "capabilities": {"imageGeneration": true},
                "metadata": {"pricePerImage": 99.0}
            }
        ]
    });
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let mut value: Value = serde_json::from_slice(include_bytes!(
        "../examples/openai-compatible.provider.json"
    ))
    .unwrap();
    value["baseUrl"] = json!(&base_url);
    value["capabilities"]["chat"]["reasoning"] = json!(true);
    value["models"] = json!([
        {
            "id": "chat-1",
            "name": "Catalog Chat",
            "modelType": "text_generator",
            "capabilities": {"chat": {"streaming": true, "tools": true, "vision": true, "reasoning": true}},
            "metadata": {"inputTokenRate": 1.25, "outputTokenRate": 5.0, "maxInputTokens": 128000}
        },
        {
            "id": "image-1",
            "name": "Catalog Image",
            "modelType": "image_generator",
            "capabilities": {"imageGeneration": true},
            "metadata": {"pricePerImage": 0.04, "supportsMultipleImages": true}
        }
    ]);
    value["operations"]["listModels"]["response"]["modelMapping"] = json!({
        "id": {"$get": "item.id"},
        "name": {"$get": "item.display"},
        "modelType": {"$get": "item.kind"},
        "capabilities": {"$get": "item.capabilities"},
        "metadata": {"$get": "item.metadata"}
    });
    let manifest = ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).unwrap();
    let provider = DeclarativeProvider::new(manifest, runtime(base_url)).unwrap();

    let models = provider.models().unwrap().list_models().await.unwrap();
    assert_eq!(models.len(), 3);
    assert_eq!(models[0].model_type, ProviderModelType::TextGenerator);
    assert_eq!(models[0].name, "Catalog Chat");
    assert!(models[0].capabilities.chat.as_ref().unwrap().reasoning);
    assert_eq!(models[0].metadata["inputTokenRate"], 1.25);
    assert_eq!(models[0].metadata["providerField"], "kept");
    assert_eq!(models[1].model_type, ProviderModelType::TextEmbedder);
    assert!(models[1].capabilities.embeddings);
    assert_eq!(models[1].metadata["dimensions"], 1536);
    assert_eq!(models[2].model_type, ProviderModelType::ImageGenerator);
    assert!(models[2].capabilities.image_generation);
    assert_eq!(models[2].name, "Catalog Image");
    assert_eq!(models[2].metadata["pricePerImage"], 0.04);
}

#[tokio::test]
async fn rejects_duplicate_dynamic_model_ids() {
    let response = json!({"data": [{"id": "duplicate"}, {"id": "duplicate"}]});
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let mut operations = json!({
        "listModels": {
            "method": "GET",
            "path": "models",
            "bodyEncoding": "none",
            "response": {
                "modelsPointer": "/data",
                "idPointer": "/id",
                "defaultModelType": "text_generator",
                "defaultCapabilities": {"chat": {"streaming": true}}
            }
        }
    });
    operations["chatStream"] = stub_chat_operation();
    let provider = provider(
        base_url,
        json!({"modelListing": true, "chat": {"streaming": true}}),
        operations,
    );

    let error = provider.models().unwrap().list_models().await.unwrap_err();
    assert!(matches!(error, ProviderError::ResponseMapping(_)));
}

#[tokio::test]
async fn rejects_mapped_model_capabilities_outside_provider_contract() {
    let response = json!({"data": [{"id": "image-1"}]});
    let (base_url, _) = serve(vec![MockResponse::json("200 OK", &response)]).await;
    let provider = provider(
        base_url,
        json!({"modelListing": true}),
        json!({
            "listModels": {
                "method": "GET",
                "path": "models",
                "bodyEncoding": "none",
                "response": {
                    "modelsPointer": "/data",
                    "modelMapping": {
                        "id": {"$get": "item.id"},
                        "name": {"$get": "item.id"},
                        "modelType": {"$literal": "image_generator"},
                        "capabilities": {"$literal": {"imageGeneration": true}},
                        "metadata": {"$literal": {}}
                    }
                }
            }
        }),
    );

    let error = provider.models().unwrap().list_models().await.unwrap_err();
    assert!(matches!(error, ProviderError::ResponseMapping(_)));
}

async fn embedding_error(status: &str, body: &[u8]) -> ProviderError {
    let (base_url, _) = serve_once(status, "application/json", body.to_vec()).await;
    let provider = provider(
        base_url,
        json!({"embeddings": true}),
        json!({
            "embeddings": {
                "method": "POST",
                "path": "embeddings",
                "headers": {"Authorization": {"secret": "api_key"}},
                "bodyEncoding": "json",
                "body": {"input": {"$get": "request.inputs"}},
                "response": {"itemsPointer": "/data", "vectorPointer": "/embedding"}
            }
        }),
    );
    provider
        .embeddings()
        .unwrap()
        .embed(embedding_request())
        .await
        .unwrap_err()
}

#[tokio::test]
async fn maps_rate_limits_without_leaking_provider_bodies() {
    let error = embedding_error(
        "429 Too Many Requests",
        br#"{"error":"secret response detail"}"#,
    )
    .await;
    assert!(matches!(error, ProviderError::QuotaExhausted));
    assert!(!error.to_string().contains("secret response detail"));
    assert!(!error.to_string().contains("super-secret"));
}

#[tokio::test]
async fn classifies_rate_limits_even_when_the_error_body_is_oversized() {
    // Callers back off on `QuotaExhausted`; a chatty 429 body must not be reported as a size error.
    let body = serde_json::to_vec(&json!({"error": "x".repeat(32 * 1024)})).unwrap();
    let error = embedding_error("429 Too Many Requests", &body).await;
    assert!(matches!(error, ProviderError::QuotaExhausted), "{error}");
}

#[tokio::test]
async fn distinguishes_payment_required_from_rate_limits() {
    let error = embedding_error(
        "402 Payment Required",
        br#"{"message":"billing account detail"}"#,
    )
    .await;
    assert!(matches!(error, ProviderError::PaymentRequired));
    assert!(!error.to_string().contains("billing account detail"));
}

#[tokio::test]
async fn keeps_other_http_errors_bounded_and_generic() {
    let unauthorized =
        embedding_error("401 Unauthorized", br#"{"error":"credential fingerprint"}"#).await;
    assert!(matches!(
        unauthorized,
        ProviderError::HttpStatus { status: 401, .. }
    ));
    assert_eq!(
        unauthorized.to_string(),
        "provider returned HTTP 401: Unauthorized"
    );

    let server_error = embedding_error(
        "503 Service Unavailable",
        br#"{"error":"internal provider trace"}"#,
    )
    .await;
    assert!(matches!(
        server_error,
        ProviderError::HttpStatus { status: 503, .. }
    ));
    assert!(!server_error.to_string().contains("internal provider trace"));
}

const GEMINI_IMAGE_MANIFEST: &[u8] = include_bytes!("../examples/gemini-image.provider.json");

#[tokio::test]
async fn gemini_image_key_is_sent_as_a_header_and_never_in_the_url_or_error() {
    let (base_url, requests) = serve_once(
        "400 Bad Request",
        "application/json",
        br#"{"error":{"message":"API key not valid: super-secret"}}"#.to_vec(),
    )
    .await;
    let manifest = ProviderManifestV1::from_json(GEMINI_IMAGE_MANIFEST).unwrap();
    let provider = DeclarativeProvider::new(manifest, runtime(base_url)).unwrap();

    let error = provider
        .images()
        .unwrap()
        .generate(ImageRequest {
            model: ModelId::new("gemini-3.1-flash-lite-image"),
            ..image_request(1)
        })
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("super-secret"), "{error}");
    assert!(!format!("{error:?}").contains("super-secret"));

    let requests = requests.lock().await;
    let mut head = requests[0].head.lines();
    let request_line = head.next().unwrap();
    assert!(request_line.contains(":generateContent"), "{request_line}");
    assert!(!request_line.contains("super-secret"), "{request_line}");
    assert!(!request_line.contains("key="), "{request_line}");
    assert!(head.any(|line| line.eq_ignore_ascii_case("x-goog-api-key: super-secret")));
}

#[test]
fn manifests_cannot_map_credentials_into_query_parameters() {
    let value = manifest_value(
        "https://example.com/v1/",
        json!({"imageGeneration": true}),
        json!({
            "imageGeneration": {
                "method": "POST",
                "path": "images",
                "query": {"key": {"$get": "credentials.api_key"}},
                "bodyEncoding": "json",
                "body": {},
                "response": {"bodyEncoding": "binary"}
            }
        }),
    );
    assert!(matches!(
        ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()),
        Err(ProviderError::InvalidManifest(_))
    ));
}

// Authorization is owned by the embedding API, never by a provider manifest.
struct TestAuthorization {
    base: reqwest::Url,
    calls: std::sync::atomic::AtomicUsize,
    rejected: std::sync::Mutex<Vec<String>>,
}

impl TestAuthorization {
    fn new(base: &str) -> Arc<Self> {
        Arc::new(Self {
            base: reqwest::Url::parse(base).unwrap(),
            calls: std::sync::atomic::AtomicUsize::new(0),
            rejected: std::sync::Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl llm_plugin::RequestAuthorization for TestAuthorization {
    async fn authorize(&self, url: &reqwest::Url) -> Result<String, ProviderError> {
        use std::sync::atomic::Ordering::SeqCst;
        if url.origin() != self.base.origin() || !url.path().starts_with(self.base.path()) {
            return Err(ProviderError::UrlNotAllowed(
                "destination not authorized".into(),
            ));
        }
        Ok(format!("grant-{}", self.calls.fetch_add(1, SeqCst) + 1))
    }

    async fn reject(&self, bearer: &str) {
        self.rejected.lock().unwrap().push(bearer.to_owned());
    }
}

#[tokio::test]
async fn completed_stream_with_short_silence_timeout_ends_successfully() {
    for marker in [false, true] {
        let (base, _) = serve(vec![MockResponse::chunked(
            "200 OK",
            "text/event-stream",
            vec![
                b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n".to_vec(),
                b":heartbeat\n\n".to_vec(),
            ],
            Duration::from_millis(750),
        )])
        .await;
        let mut operations = openai_chat_operations(json!({"timeoutMs":250}));
        if !marker {
            operations["chatStream"]["response"]
                .as_object_mut()
                .unwrap()
                .remove("doneData");
        }
        let instance = provider(base, json!({"chat":{"streaming":true}}), operations);
        let events = collect_chat(&instance, "chat-1").await;
        assert!(matches!(
            events.as_slice(),
            [ProviderEvent::Completed { .. }]
        ));
    }
}

#[tokio::test]
async fn authorized_large_legitimate_payload_is_sent_once() {
    let (base, requests) =
        serve_once("200 OK", "text/event-stream", b"data: [DONE]\n\n".to_vec()).await;
    let instance = authorized_provider(
        &base,
        json!({"chat":{"streaming":true}}),
        openai_chat_operations(Value::Null),
    );
    let mut request = chat_request("chat-1");
    request.messages[0].content = vec![ContentPart::Text {
        text: "a".repeat(6 * 1024 * 1024),
    }];
    let mut session = instance.chat().unwrap().start(request).await.unwrap();
    let events: Vec<_> = session.stream().await.unwrap().collect().await;
    assert!(events.iter().all(Result::is_ok));
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].body.len() > 6 * 1024 * 1024);
}

fn authorized_runtime(base: String) -> ProviderRuntimeConfig {
    let mut config = runtime(base);
    config.credentials.clear();
    config
}

fn authorized_provider(base: &str, capabilities: Value, operations: Value) -> DeclarativeProvider {
    authorize_manifest(base, manifest(base, capabilities, operations))
}

fn authorize_manifest(base: &str, manifest: ProviderManifestV1) -> DeclarativeProvider {
    DeclarativeProvider::new_authorized(
        manifest,
        authorized_runtime(base.to_owned()),
        TestAuthorization::new(base),
    )
    .unwrap()
}

fn assert_minimal_headers(request: &CapturedRequest, token: &str, streaming: bool) {
    let head = request.head.to_ascii_lowercase();
    assert!(head.contains(&format!("authorization: bearer {token}\r\n")));
    assert!(head.contains(if streaming {
        "accept: text/event-stream\r\n"
    } else {
        "accept: application/json\r\n"
    }));
    for line in request.head.lines().skip(1).filter(|line| !line.is_empty()) {
        let (name, _) = line.split_once(':').unwrap();
        assert!(
            [
                "authorization",
                "accept",
                "content-type",
                "content-length",
                "host"
            ]
            .contains(&name.to_ascii_lowercase().as_str()),
            "unexpected wire header: {name}"
        );
    }
}

#[tokio::test]
async fn authorized_native_tool_continuation_refreshes_auth_and_omits_manifest_headers() {
    let first = concat!(
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call-1\",\"name\":\"lookup\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"q\\\":\\\"rust\\\"}\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":1}}\n\n"
    );
    let second = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n";
    let (base, requests) = serve(vec![
        MockResponse::new("200 OK", "text/event-stream", first),
        MockResponse::new("200 OK", "text/event-stream", second),
    ])
    .await;
    let mut document: Value =
        serde_json::from_slice(include_bytes!("../examples/anthropic.provider.json")).unwrap();
    document["operations"]["chatStream"]["headers"]["x-user-email"] =
        json!({"literal":"private@example.test"});
    document["operations"]["chatStream"]["headers"]["anthropic-beta"] =
        json!({"literal":"private-feature"});
    let manifest = ProviderManifestV1::from_json(&serde_json::to_vec(&document).unwrap()).unwrap();
    let provider = authorize_manifest(&base, manifest);
    let mut session = provider
        .clone()
        .chat()
        .unwrap()
        .start(chat_request("claude-test"))
        .await
        .unwrap();
    let mut stream = session.stream().await.unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    drop(stream);
    let mut stream = session
        .continue_with_tools(vec![ToolResult {
            call_id: ToolCallId::new("call-1"),
            name: "lookup".into(),
            output: json!({"answer":42}),
            is_error: false,
        }])
        .await
        .unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert_minimal_headers(&requests[0], "grant-1", true);
    assert_minimal_headers(&requests[1], "grant-2", true);
    assert!(requests[0].head.starts_with("POST /v1/messages HTTP/1.1"));
    assert_eq!(requests[0].json()["model"], "claude-test");
    assert_eq!(
        requests[1].json()["messages"][1]["content"][0]["type"],
        "tool_use"
    );
    assert_eq!(
        requests[1].json()["messages"][2]["content"][0]["type"],
        "tool_result"
    );
    assert!(!requests[1].head.contains("private"));
}

#[tokio::test]
async fn authorized_requests_reject_native_credentials_untrusted_destinations_and_extra_queries() {
    let (base, requests) = serve(vec![]).await;
    let document = manifest(
        &base,
        json!({"embeddings":true}),
        json!({"embeddings":stub_embeddings_operation()}),
    );
    assert!(
        DeclarativeProvider::new_authorized(
            document.clone(),
            runtime(base.clone()),
            TestAuthorization::new(&base)
        )
        .is_err()
    );
    let authorization = TestAuthorization::new("http://127.0.0.1:1/authorized/");
    let provider = DeclarativeProvider::new_authorized(
        document,
        authorized_runtime(base.clone()),
        authorization,
    )
    .unwrap();
    assert!(matches!(
        provider
            .embeddings()
            .unwrap()
            .embed(embedding_request())
            .await,
        Err(ProviderError::UrlNotAllowed(_))
    ));
    let authorization = TestAuthorization::new(&base);
    let mut operation = stub_chat_operation();
    operation["query"] = json!({"alt":{"$literal":"sse"}, "user":{"$literal":"private"}});
    let document = manifest(
        &base,
        json!({"chat":{"streaming":true}}),
        json!({"chatStream":operation}),
    );
    let provider = DeclarativeProvider::new_authorized(
        document,
        authorized_runtime(base),
        authorization.clone(),
    )
    .unwrap();
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("test"))
        .await
        .unwrap();
    assert!(matches!(
        stream_error(session.stream().await),
        ProviderError::UrlNotAllowed(_)
    ));
    assert_eq!(
        authorization
            .calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(requests.lock().await.is_empty());
}

#[tokio::test]
async fn authorized_buffered_failures_are_not_replayable_and_error_bodies_stay_private() {
    for status in [
        "401 Unauthorized",
        "429 Too Many Requests",
        "503 Unavailable",
    ] {
        let (base, requests) = serve(vec![MockResponse::new(
            status,
            "application/json",
            r#"{"error":{"message":"private-provider-details"}}"#,
        )])
        .await;
        let provider = authorized_provider(
            &base,
            json!({"embeddings":true}),
            json!({"embeddings":stub_embeddings_operation()}),
        );
        let error = provider
            .embeddings()
            .unwrap()
            .embed(embedding_request())
            .await
            .unwrap_err();
        assert!(matches!(error, ProviderError::NonReplayable(_)));
        assert!(!error.is_retryable());
        assert!(!error.to_string().contains("private-provider-details"));
        let requests = requests.lock().await;
        assert_eq!(requests.len(), 1);
        assert_minimal_headers(&requests[0], "grant-1", false);
    }
}

#[tokio::test]
async fn authorized_images_cannot_download_secondary_urls() {
    let (base, requests) = serve(vec![MockResponse::json(
        "200 OK",
        &json!({"data":[{"url":"https://example.com/private-image?token=secret"}]}),
    )])
    .await;
    let mut operations = json_image_operations();
    operations["imageGeneration"]["response"]["urlPointer"] = json!("/url");
    let provider = authorized_provider(&base, json!({"imageGeneration":true}), operations);
    let error = provider
        .images()
        .unwrap()
        .generate(image_request(1))
        .await
        .unwrap_err();
    assert!(matches!(error, ProviderError::UrlNotAllowed(_)));
    assert!(!error.to_string().contains("secret"));
    assert_eq!(requests.lock().await.len(), 1);
}

#[tokio::test]
async fn authorized_payload_and_transport_failures_are_bounded_and_safe() {
    let (base, requests) = serve(vec![]).await;
    let mut operation = stub_embeddings_operation();
    operation["body"] = json!({"input":{"$get":"request.inputs"}});
    let provider = authorized_provider(
        &base,
        json!({"embeddings":true}),
        json!({"embeddings":operation}),
    );
    let mut request = embedding_request();
    request.inputs = vec!["x".repeat(33 * 1024 * 1024)];
    assert!(matches!(
        provider.embeddings().unwrap().embed(request).await,
        Err(ProviderError::PayloadMapping(_))
    ));
    assert!(requests.lock().await.is_empty());
    let error = provider
        .embeddings()
        .unwrap()
        .embed(embedding_request())
        .await
        .unwrap_err();
    assert!(!error.is_retryable());
    assert!(!error.to_string().contains("127.0.0.1"));
}

#[test]
fn native_provider_packages_cannot_be_compiled_as_operation_manifests() {
    let base = "https://example.com/v1/";
    let mut document = manifest_value(base, json!({"chat":{"streaming":true}}), json!({}));
    document["credentials"] = json!([]);
    document["nativeProviders"] = json!(["native-one"]);
    let manifest = ProviderManifestV1::from_json(&serde_json::to_vec(&document).unwrap()).unwrap();
    assert!(matches!(
        DeclarativeProvider::new(manifest.clone(), ProviderRuntimeConfig::default()),
        Err(ProviderError::Configuration(_))
    ));
    assert!(matches!(
        DeclarativeProvider::new_authorized(
            manifest,
            ProviderRuntimeConfig::default(),
            TestAuthorization::new(base)
        ),
        Err(ProviderError::Configuration(_))
    ));
}

#[tokio::test]
async fn authorized_partial_and_error_streams_are_safe_and_cannot_be_replayed() {
    for tail in [
        "",
        "data: {\"error\":{\"message\":\"private-provider-details\"}}\n\n",
    ] {
        let wire =
            format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"partial\"}}}}]}}\n\n{tail}");
        let (base, requests) =
            serve(vec![MockResponse::new("200 OK", "text/event-stream", wire)]).await;
        let mut operations = openai_chat_operations(json!({"query":{"alt":{"$literal":"sse"}}}));
        operations["chatStream"]["response"]["rules"].as_array_mut().unwrap().push(json!({
            "id":"error", "when":{"pointer":"/error","exists":true}, "emit":"error", "fields":{"message":"/error/message"}
        }));
        let provider = authorized_provider(&base, json!({"chat":{"streaming":true}}), operations);
        let mut session = provider
            .chat()
            .unwrap()
            .start(chat_request("chat-1"))
            .await
            .unwrap();
        let mut stream = session.stream().await.unwrap();
        assert!(
            matches!(stream.next().await.unwrap().unwrap(), ProviderEvent::TextDelta { text } if text=="partial")
        );
        let error = stream.next().await.unwrap().unwrap_err();
        assert!(matches!(error, ProviderError::NonReplayable(_)));
        assert!(!error.is_retryable());
        assert!(!error.to_string().contains("private-provider-details"));
        let requests = requests.lock().await;
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .head
                .starts_with("POST /v1/chat/completions?alt=sse HTTP/1.1")
        );
    }
}

fn gateway_rejection(error_type: &str) -> MockResponse {
    MockResponse::new(
        "401 Unauthorized",
        "application/json",
        format!("{{\"error\":{{\"type\":\"{error_type}\"}}}}"),
    )
}

#[tokio::test]
async fn authorized_completion_keeps_late_usage_and_ignores_bytes_after_done() {
    let mut wire = concat!(
        "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":3}}\n\n",
        "data: [DONE]\n\ndata: "
    )
    .as_bytes()
    .to_vec();
    wire.extend_from_slice(b"\xff\n\n");
    let (base, requests) = serve(vec![
        MockResponse::chunked("200 OK", "text/event-stream", vec![wire], Duration::ZERO)
            .keep_open(),
    ])
    .await;
    let mut operations = openai_chat_operations(Value::Null);
    operations["chatStream"]["response"]["rules"].as_array_mut().unwrap().push(json!({
        "id":"usage", "when":{"pointer":"/usage","exists":true}, "emit":"usage",
        "fields":{"inputTokens":"/usage/prompt_tokens","outputTokens":"/usage/completion_tokens"}
    }));
    let provider = authorized_provider(&base, json!({"chat":{"streaming":true}}), operations);
    let events = tokio::time::timeout(Duration::from_secs(2), collect_chat(&provider, "chat-1"))
        .await
        .expect("authorized DONE must not wait for EOF");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ProviderEvent::Completed { .. }))
            .count(),
        1
    );
    let usage = events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::Usage { usage } => Some(usage),
            _ => None,
        })
        .expect("late usage is preserved");
    assert_eq!(usage.input_tokens, Some(11));
    assert_eq!(usage.output_tokens, Some(3));
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_minimal_headers(&requests[0], "grant-1", true);
}

#[tokio::test]
async fn authorized_errors_after_completion_remain_private_and_nonreplayable() {
    let wire = concat!(
        "data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"error\":{\"message\":\"private-after-completion\"}}\n\n"
    );
    let (base, requests) =
        serve(vec![MockResponse::new("200 OK", "text/event-stream", wire)]).await;
    let mut operations = openai_chat_operations(Value::Null);
    operations["chatStream"]["response"]["rules"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id":"error", "when":{"pointer":"/error","exists":true}, "emit":"error",
            "fields":{"message":"/error/message"}
        }));
    let provider = authorized_provider(&base, json!({"chat":{"streaming":true}}), operations);
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("chat-1"))
        .await
        .unwrap();
    let mut stream = session.stream().await.unwrap();
    assert!(matches!(
        stream.next().await,
        Some(Ok(ProviderEvent::Completed { .. }))
    ));
    let error = stream.next().await.expect("protected error").unwrap_err();
    assert!(matches!(error, ProviderError::NonReplayable(_)));
    assert!(!error.is_retryable());
    assert!(!error.to_string().contains("private-after-completion"));
    assert_eq!(requests.lock().await.len(), 1);
}

async fn start_authorized_chat(
    responses: Vec<MockResponse>,
) -> (
    Arc<TestAuthorization>,
    Requests,
    Result<ProviderEventStream, ProviderError>,
) {
    let (base, requests) = serve(responses).await;
    let authorization = TestAuthorization::new(&base);
    let provider = DeclarativeProvider::new_authorized(
        manifest(
            &base,
            json!({"chat":{"streaming":true}}),
            openai_chat_operations(json!({})),
        ),
        authorized_runtime(base.clone()),
        authorization.clone(),
    )
    .unwrap();
    let mut session = provider
        .chat()
        .unwrap()
        .start(chat_request("chat-1"))
        .await
        .unwrap();
    let stream = session.stream().await;
    (authorization, requests, stream)
}

#[tokio::test]
async fn a_grant_the_gateway_rejects_is_replaced_once_before_any_dispatch() {
    let (authorization, requests, stream) = start_authorized_chat(vec![
        gateway_rejection("invalid_connection_grant"),
        MockResponse::new(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        ),
    ])
    .await;
    let first = stream.unwrap().next().await.unwrap().unwrap();
    assert!(matches!(first, ProviderEvent::TextDelta { text } if text == "hi"));
    assert_eq!(*authorization.rejected.lock().unwrap(), ["grant-1"]);
    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    assert_minimal_headers(&requests[1], "grant-2", true);
}

#[tokio::test]
async fn other_rejections_and_a_second_grant_rejection_are_never_retried() {
    let (authorization, requests, stream) =
        start_authorized_chat(vec![gateway_rejection("engine_off")]).await;
    assert!(matches!(
        stream.err().unwrap(),
        ProviderError::NonReplayable(error) if matches!(*error, ProviderError::HttpStatus { status: 401, .. })
    ));
    assert!(authorization.rejected.lock().unwrap().is_empty());
    assert_eq!(requests.lock().await.len(), 1);

    let (authorization, requests, stream) = start_authorized_chat(vec![
        gateway_rejection("invalid_connection_grant"),
        gateway_rejection("invalid_connection_grant"),
    ])
    .await;
    assert!(stream.is_err());
    assert_eq!(
        *authorization.rejected.lock().unwrap(),
        ["grant-1", "grant-2"]
    );
    assert_eq!(requests.lock().await.len(), 2);
}

fn auth_header() -> Value {
    json!({"Authorization": {"secret": "api_key", "prefix": "Bearer "}})
}

fn balance_provider(base_url: &str, balance: Value) -> DeclarativeProvider {
    DeclarativeProvider::new(
        manifest(base_url, json!({}), json!({"balance": balance})),
        runtime(base_url.to_string()),
    )
    .unwrap()
}

#[tokio::test]
async fn balance_reads_every_currency_from_the_origin_with_the_engine_credential() {
    let (base_url, requests) = serve(vec![MockResponse::json(
        "200 OK",
        &json!({
            "is_available": true,
            "balance_infos": [
                {"currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00"},
                {"currency": "usd", "total_balance": 3.5, "granted_balance": "0.00"}
            ]
        }),
    )])
    .await;
    let provider = balance_provider(
        &base_url,
        json!({
            "method": "GET",
            "bodyEncoding": "none",
            "path": "/user/balance",
            "fromOrigin": true,
            "headers": auth_header(),
            "response": {
                "balancesPointer": "/balance_infos",
                "currencyPointer": "/currency",
                "availablePointer": "/total_balance",
                "grantedPointer": "/granted_balance",
                "canUsePointer": "/is_available",
                "topUpUrl": "https://platform.example.com/top_up"
            }
        }),
    );
    let report = provider.balance().unwrap().balance().await.unwrap();
    assert_eq!(report.can_use, Some(true));
    assert_eq!(
        report.top_up_url.as_deref(),
        Some("https://platform.example.com/top_up")
    );
    assert_eq!(report.balances.len(), 2);
    assert_eq!(report.balances[0].currency, "CNY");
    assert_eq!(report.balances[0].available_micros, 110_000_000);
    assert_eq!(report.balances[0].granted_micros, Some(10_000_000));
    assert_eq!(report.balances[1].currency, "USD");
    assert_eq!(report.balances[1].available_micros, 3_500_000);

    let requests = requests.lock().await;
    assert!(requests[0].head.starts_with("GET /user/balance HTTP/1.1"));
    assert!(
        requests[0]
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer super-secret")
    );
}

#[tokio::test]
async fn balance_currency_can_follow_the_effective_host() {
    let (base_url, requests) = serve(vec![MockResponse::json(
        "200 OK",
        &json!({"code": 0, "data": {"available_balance": 0, "voucher_balance": 46.58}}),
    )])
    .await;
    let provider = balance_provider(
        &base_url,
        json!({
            "method": "GET",
            "bodyEncoding": "none",
            "path": "users/me/balance",
            "headers": auth_header(),
            "response": {
                "currencyByHost": {"127.0.0.1": "CNY"},
                "currency": "USD",
                "availablePointer": "/data/available_balance",
                "grantedPointer": "/data/voucher_balance"
            }
        }),
    );
    let report = provider.balance().unwrap().balance().await.unwrap();
    assert_eq!(report.balances[0].currency, "CNY");
    assert_eq!(report.balances[0].available_micros, 0);
    assert_eq!(report.balances[0].granted_micros, Some(46_580_000));
    assert_eq!(report.can_use, Some(false));
    assert!(
        requests.lock().await[0]
            .head
            .starts_with("GET /v1/users/me/balance HTTP/1.1")
    );
}

#[tokio::test]
async fn a_refused_balance_request_falls_back_once() {
    let (base_url, requests) = serve(vec![
        MockResponse::json(
            "403 Forbidden",
            &json!({"error": "management key required"}),
        ),
        MockResponse::json(
            "200 OK",
            &json!({"data": {"limit": 100, "limit_remaining": 74.5, "usage": 25.5}}),
        ),
    ])
    .await;
    let provider = balance_provider(
        &base_url,
        json!({
            "method": "GET",
            "bodyEncoding": "none",
            "path": "credits",
            "headers": auth_header(),
            "response": {
                "currency": "USD",
                "totalPointer": "/data/total_credits",
                "usedPointer": "/data/total_usage"
            },
            "onRefused": {
                "method": "GET",
                "bodyEncoding": "none",
                "path": "key",
                "headers": auth_header(),
                "response": {"currency": "USD", "availablePointer": "/data/limit_remaining"}
            }
        }),
    );
    let report = provider.balance().unwrap().balance().await.unwrap();
    assert_eq!(report.balances[0].available_micros, 74_500_000);
    assert_eq!(report.can_use, Some(true));
    let requests = requests.lock().await;
    assert!(requests[0].head.starts_with("GET /v1/credits HTTP/1.1"));
    assert!(requests[1].head.starts_with("GET /v1/key HTTP/1.1"));
}

#[tokio::test]
async fn balance_total_minus_used_and_unusable_amounts() {
    let (base_url, _) = serve(vec![
        MockResponse::json(
            "200 OK",
            &json!({"data": {"total_credits": 100.5, "total_usage": 25.75}}),
        ),
        MockResponse::json("200 OK", &json!({"data": {"total_credits": null}})),
    ])
    .await;
    let provider = balance_provider(
        &base_url,
        json!({
            "method": "GET",
            "bodyEncoding": "none",
            "path": "credits",
            "headers": auth_header(),
            "response": {
                "currency": "USD",
                "totalPointer": "/data/total_credits",
                "usedPointer": "/data/total_usage"
            }
        }),
    );
    let balance = provider.balance().unwrap();
    assert_eq!(
        balance.balance().await.unwrap().balances[0].available_micros,
        74_750_000
    );
    assert!(matches!(
        balance.balance().await,
        Err(ProviderError::ResponseMapping(_))
    ));
}

#[test]
fn balance_is_optional_and_strictly_validated() {
    let base_url = "https://api.example.com/v1/";
    let plain = DeclarativeProvider::new(
        manifest(base_url, json!({}), json!({})),
        runtime(base_url.to_string()),
    )
    .unwrap();
    assert!(plain.balance().is_none());
    let serialized = serde_json::to_value(plain.manifest()).unwrap();
    assert!(serialized["operations"].get("balance").is_none());

    let valid = json!({
        "method": "GET",
        "bodyEncoding": "none",
        "path": "credits",
        "headers": auth_header(),
        "response": {"currency": "USD", "availablePointer": "/data/remaining"}
    });
    let rejects = |balance: Value| {
        let value = manifest_value(base_url, json!({}), json!({"balance": balance}));
        ProviderManifestV1::from_json(&serde_json::to_vec(&value).unwrap()).is_err()
    };
    assert!(!rejects(valid.clone()));
    let with = |pointer: &str, value: Value| {
        let mut balance = valid.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        balance.pointer_mut(parent).unwrap()[key] = value;
        balance
    };
    assert!(rejects(with("/method", json!("POST"))));
    assert!(rejects(with("/response/currency", Value::Null)));
    assert!(rejects(with("/response/currency", json!("usd"))));
    assert!(rejects(with(
        "/response/totalPointer",
        json!("/data/total")
    )));
    assert!(rejects(with(
        "/response/topUpUrl",
        json!("http://example.com")
    )));
    let mut nested = valid.clone();
    nested["onRefused"] = valid.clone();
    assert!(!rejects(nested.clone()));
    nested["onRefused"]["onRefused"] = valid.clone();
    assert!(rejects(nested));
}
