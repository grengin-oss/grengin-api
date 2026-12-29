// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use std::future::Future;

use serde_json::{Value, json};

use crate::state::StreamCancel;

const MODEL_OUTPUT_LIMIT: usize = 256 * 1024;
const STORED_RESULT_LIMIT: usize = 1024 * 1024;

pub fn output_for_model(output: Value) -> Value {
    capped(output, MODEL_OUTPUT_LIMIT)
}

pub fn result_for_storage(result: Value) -> Value {
    capped(result, STORED_RESULT_LIMIT)
}

// A remote MCP server's result has no size limit of its own; plugin connectors cap theirs at 1 MiB.
fn capped(value: Value, limit: usize) -> Value {
    let text = value.to_string();
    if text.len() <= limit {
        return value;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    json!({"truncated": true, "omitted_bytes": text.len() - end, "text": &text[..end]})
}

pub async fn cancellable_tool_call<T>(
    cancel: &StreamCancel,
    call: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        result = call => Some(result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_results_are_cut_to_valid_json_that_keeps_the_start() {
        let small = json!({"issues": [{"key": "ENG-1"}]});
        assert_eq!(output_for_model(small.clone()), small);
        let big = json!({"text": "é".repeat(MODEL_OUTPUT_LIMIT)});
        let full = big.to_string();
        let cut = output_for_model(big.clone());
        let text = cut["text"].as_str().unwrap();
        assert_eq!(cut["truncated"], true);
        assert!(text.len() <= MODEL_OUTPUT_LIMIT && full.starts_with(text));
        assert_eq!(
            cut["omitted_bytes"].as_u64().unwrap() as usize,
            full.len() - text.len()
        );
        assert!(serde_json::from_str::<Value>(&cut.to_string()).is_ok());
        assert_eq!(result_for_storage(big.clone()), big);
    }
    use crate::models::messages::StopReason;
    use std::sync::Arc;
    use tokio::sync::{Mutex, Notify};
    use uuid::Uuid;

    #[tokio::test]
    async fn cancelled_calls_never_enter_the_live_access_query_or_dispatch() {
        use crate::{
            models::mcp_servers::McpTransportType,
            services::{mcp_client::McpServerClient, mcp_tools::call_with_current_access},
        };
        use sea_orm::DatabaseConnection;
        use serde_json::json;

        let db = DatabaseConnection::Disconnected;
        let client = McpServerClient::new(
            Uuid::new_v4(),
            "combined guard".into(),
            McpTransportType::Http,
            Some("http://127.0.0.1:9/mcp".into()),
            json!({}),
            None,
        );
        let cancel = StreamCancel::new(Uuid::new_v4());
        cancel.cancel(StopReason::UserCancelled);
        let stopped = cancellable_tool_call(
            &cancel,
            call_with_current_access(&db, &client, "tool", json!({}), None, Uuid::new_v4(), None),
        )
        .await;
        assert!(stopped.is_none());
    }

    #[tokio::test]
    async fn stop_drops_the_active_call_and_releases_its_lease() {
        let cancel = Arc::new(StreamCancel::new(Uuid::new_v4()));
        let lease = Arc::new(Mutex::new(()));
        let entered = Arc::new(Notify::new());
        let task = tokio::spawn({
            let cancel = cancel.clone();
            let lease = lease.clone();
            let entered = entered.clone();
            async move {
                cancellable_tool_call(&cancel, async {
                    let _lease = lease.lock().await;
                    entered.notify_one();
                    std::future::pending::<()>().await;
                })
                .await
            }
        });
        entered.notified().await;
        cancel.cancel(StopReason::UserCancelled);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), task)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        assert!(lease.try_lock().is_ok());
    }

    #[tokio::test]
    async fn an_already_cancelled_chat_never_dispatches_the_tool() {
        let cancel = StreamCancel::new(Uuid::new_v4());
        cancel.cancel(StopReason::UserCancelled);
        let mut dispatched = false;
        assert!(
            cancellable_tool_call(&cancel, async {
                dispatched = true;
            })
            .await
            .is_none()
        );
        assert!(!dispatched);
    }

    #[tokio::test]
    async fn stop_cancels_a_real_remote_call_without_starting_the_next_tool_round() {
        use crate::{
            models::mcp_servers::McpTransportType,
            services::{
                chat_stream_helpers::{ToolRoundOutcome, next_tool_round},
                mcp_client::McpServerClient,
            },
        };
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
        use serde_json::{Value, json};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let cancelled_at_server = Arc::new(Notify::new());
        let router = Router::new().route("/mcp", post({
            let calls = calls.clone();
            let entered = entered.clone();
            let cancelled_at_server = cancelled_at_server.clone();
            move |Json(message): Json<Value>| {
                let calls = calls.clone();
                let entered = entered.clone();
                let cancelled_at_server = cancelled_at_server.clone();
                async move {
                    if message.get("id").is_none() {
                        if message["method"] == "notifications/cancelled" {
                            cancelled_at_server.notify_one();
                        }
                        return StatusCode::ACCEPTED.into_response();
                    }
                    let result = match message["method"].as_str().unwrap() {
                        "initialize" => json!({"protocolVersion":message["params"]["protocolVersion"],
                            "capabilities":{"tools":{}},"serverInfo":{"name":"stop", "version":"1"}}),
                        "tools/call" => {
                            calls.fetch_add(1, Ordering::SeqCst);
                            if message["params"]["name"] == "hang" {
                                entered.notify_one();
                                std::future::pending::<()>().await;
                            }
                            json!({"content":[]})
                        }
                        _ => return StatusCode::BAD_REQUEST.into_response(),
                    };
                    Json(json!({"jsonrpc":"2.0","id":message["id"],"result":result})).into_response()
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = Arc::new(McpServerClient::new(
            Uuid::new_v4(),
            "stop".into(),
            McpTransportType::Http,
            Some(url),
            json!({}),
            None,
        ));
        let user = Uuid::new_v4();
        let cancel = Arc::new(StreamCancel::new(Uuid::new_v4()));
        let task = tokio::spawn({
            let cancel = cancel.clone();
            let client = client.clone();
            async move {
                for name in ["hang", "must-not-run"] {
                    let result = cancellable_tool_call(
                        &cancel,
                        client.call_tool(name, json!({}), Some("fixture".into()), Some(user), None),
                    )
                    .await;
                    if result.is_none() {
                        break;
                    }
                    result.unwrap().unwrap();
                }
                next_tool_round(cancel.is_cancelled(), false, true)
            }
        });
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        cancel.cancel(StopReason::UserCancelled);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap(),
            ToolRoundOutcome::ReportCancel
        ));
        tokio::time::timeout(Duration::from_secs(1), cancelled_at_server.notified())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::timeout(
            Duration::from_secs(1),
            client.call_tool("probe", json!({}), Some("fixture".into()), Some(user), None),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn a_chat_keeps_its_session_and_each_question_reaches_the_call_that_caused_it() {
        use crate::{
            models::mcp_servers::McpTransportType,
            services::{
                mcp_client::{McpClientError, McpServerClient},
                mcp_elicitation::{ChatSession, ElicitationAnswer, SessionMessage},
            },
        };
        use axum::response::sse::{Event, Sse};
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
        use futures_util::{StreamExt, stream};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;
        let initialized = Arc::new(AtomicUsize::new(0));
        let answered = Arc::new(tokio::sync::Notify::new());
        let router = Router::new().route(
            "/mcp",
            post({
                let initialized = initialized.clone();
                move |Json(message): Json<Value>| {
                    let initialized = initialized.clone();
                    let answered = answered.clone();
                    async move {
                        if message.get("method").is_none() {
                            assert_eq!(message["result"]["content"]["name"], message["id"]);
                            answered.notify_one();
                            return StatusCode::ACCEPTED.into_response();
                        }
                        if message.get("id").is_none() {
                            return StatusCode::ACCEPTED.into_response();
                        }
                        let reply = |result: Value| {
                            serde_json::json!({"jsonrpc":"2.0", "id":message["id"], "result":result})
                        };
                        if message["method"] == "initialize" {
                            initialized.fetch_add(1, Ordering::SeqCst);
                            assert!(message["params"]["capabilities"]["elicitation"].is_object());
                            return Json(reply(serde_json::json!({
                                "protocolVersion":message["params"]["protocolVersion"],
                                "capabilities":{"tools":{}}, "serverInfo":{"name":"asks", "version":"1"}
                            }))).into_response();
                        }
                        let name = message["params"]["arguments"]["ask"].clone();
                        if name == "never" {
                            std::future::pending::<()>().await;
                        }
                        let question = serde_json::json!({
                            "jsonrpc":"2.0", "id":name, "method":"elicitation/create",
                            "params":{"message":name, "requestedSchema":{
                                "type":"object", "properties":{"name":{"type":"string"}}
                            }}
                        });
                        let result = reply(serde_json::json!({"content":[{"type":"text","text":"ok"}]}));
                        let events = stream::once(async move { question })
                            .chain(stream::once(async move {
                                answered.notified().await;
                                result
                            }))
                            .map(|event| {
                                Ok::<_, std::convert::Infallible>(Event::default().data(event.to_string()))
                            });
                        Sse::new(Box::pin(events)).into_response()
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = McpServerClient::new(
            Uuid::new_v4(),
            "asks".into(),
            McpTransportType::Http,
            Some(url),
            serde_json::json!({"transport_config":{"tool_timeout_ms":1000}}),
            None,
        );
        let (user, chat, other_chat) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let ask = async |conversation_id: Uuid, name: &str| {
            let (sink, mut messages) = tokio::sync::mpsc::channel(4);
            let call = client.call_tool(
                "ask",
                serde_json::json!({"ask": name}),
                None,
                Some(user),
                Some(ChatSession {
                    conversation_id,
                    sink,
                }),
            );
            let user_answers = async {
                while let Some(message) = messages.recv().await {
                    let SessionMessage::Elicitation(prompt) = message else {
                        panic!("expected a question");
                    };
                    let answer = ElicitationAnswer::Accept(serde_json::json!({"name": name}));
                    prompt.respond.send(answer.into_result()).unwrap();
                }
            };
            tokio::join!(call, user_answers).0
        };
        ask(chat, "first").await.unwrap();
        ask(chat, "second").await.unwrap();
        assert_eq!(
            initialized.load(Ordering::SeqCst),
            1,
            "one chat, one session"
        );
        ask(other_chat, "third").await.unwrap();
        assert_eq!(
            initialized.load(Ordering::SeqCst),
            2,
            "chats don't share one"
        );
        assert!(matches!(
            ask(chat, "never").await,
            Err(McpClientError::Timeout(_))
        ));
        ask(chat, "fourth").await.unwrap();
        assert_eq!(
            initialized.load(Ordering::SeqCst),
            3,
            "a cut-short call drops its session"
        );
        client.invalidate_user_session(user).await;
        ask(chat, "fifth").await.unwrap();
        assert_eq!(
            initialized.load(Ordering::SeqCst),
            4,
            "disconnecting ends the user's chats"
        );
        server.abort();
    }

    #[tokio::test]
    async fn late_or_unlabelled_messages_never_reach_the_chats_next_call() {
        use crate::{
            models::mcp_servers::McpTransportType,
            services::{
                mcp_client::McpServerClient,
                mcp_elicitation::{ChatSession, ElicitationAnswer, SessionMessage},
            },
        };
        use axum::response::sse::{Event, Sse};
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
        use futures_util::{Stream, stream};
        use std::convert::Infallible;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;
        use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

        fn sse(
            messages: UnboundedReceiver<Value>,
        ) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
            Sse::new(Box::pin(stream::unfold(messages, async |mut messages| {
                let message = messages.recv().await?;
                Some((Ok(Event::default().data(message.to_string())), messages))
            })))
        }

        #[derive(Default)]
        struct Connector {
            sessions: usize,
            standalone: Option<UnboundedSender<Value>>,
            standalone_stream: Option<UnboundedReceiver<Value>>,
            running: Option<(UnboundedSender<Value>, Value)>,
            progress_tokens: Vec<Value>,
            answers: Vec<String>,
        }
        let state = Arc::new(Mutex::new(Connector::default()));
        let on_get = {
            let state = state.clone();
            async move || match state.lock().unwrap().standalone_stream.take() {
                Some(messages) => sse(messages).into_response(),
                None => StatusCode::METHOD_NOT_ALLOWED.into_response(),
            }
        };
        let on_post = {
            let state = state.clone();
            async move |Json(message): Json<Value>| {
                let mut state = state.lock().unwrap();
                let id = message["id"].clone();
                let Some(method) = message["method"].as_str() else {
                    let answer = message["result"]["action"].as_str().unwrap();
                    state.answers.push(answer.to_string());
                    let (call, id) = state.running.take().unwrap();
                    call.send(
                        serde_json::json!({"jsonrpc":"2.0", "id":id, "result":{"content":[]}}),
                    )
                    .unwrap();
                    return StatusCode::ACCEPTED.into_response();
                };
                match method {
                    "initialize" => {
                        let (sender, messages) = unbounded_channel();
                        state.sessions += 1;
                        state.progress_tokens.clear();
                        state.standalone = Some(sender);
                        state.standalone_stream = Some(messages);
                        let session = [("mcp-session-id", state.sessions.to_string())];
                        let result = serde_json::json!({
                            "protocolVersion":"2025-06-18", "capabilities":{"tools":{}},
                            "serverInfo":{"name":"unlabelled", "version":"1"}
                        });
                        let reply = serde_json::json!({"jsonrpc":"2.0", "id":id, "result":result});
                        (session, Json(reply)).into_response()
                    }
                    "tools/call" => {
                        let (call, messages) = unbounded_channel();
                        let own = message["params"]["_meta"]["progressToken"].clone();
                        state.progress_tokens.push(own);
                        for (index, token) in state.progress_tokens.iter().enumerate() {
                            call.send(serde_json::json!({
                                "jsonrpc":"2.0", "method":"notifications/progress",
                                "params":{"progressToken":token, "progress":index + 1}
                            }))
                            .unwrap();
                        }
                        if message["params"]["arguments"]["ask"] == true {
                            let question = serde_json::json!({
                                "jsonrpc":"2.0", "id":"question", "method":"elicitation/create",
                                "params":{"message":"Which?", "requestedSchema":{
                                    "type":"object", "properties":{}
                                }}
                            });
                            state.standalone.as_ref().unwrap().send(question).unwrap();
                            state.running = Some((call, id));
                        } else {
                            let result = serde_json::json!({"content":[]});
                            call.send(
                                serde_json::json!({"jsonrpc":"2.0", "id":id, "result":result}),
                            )
                            .unwrap();
                        }
                        sse(messages).into_response()
                    }
                    _ => StatusCode::ACCEPTED.into_response(),
                }
            }
        };
        let router = Router::new().route("/mcp", post(on_post).get(on_get));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = McpServerClient::new(
            Uuid::new_v4(),
            "unlabelled".into(),
            McpTransportType::Http,
            Some(url),
            serde_json::json!({"transport_config":{"tool_timeout_ms":5000}}),
            None,
        );
        let (user, conversation_id) = (Uuid::new_v4(), Uuid::new_v4());
        let call = async |ask: bool| {
            let (sink, mut messages) = tokio::sync::mpsc::channel(8);
            let chat = ChatSession {
                conversation_id,
                sink,
            };
            let arguments = serde_json::json!({"ask": ask});
            let running = client.call_tool("ask", arguments, None, Some(user), Some(chat));
            let shown = async {
                let (mut progress, mut questions) = (Vec::new(), 0);
                while let Some(message) = messages.recv().await {
                    match message {
                        SessionMessage::Progress(update) => progress.push(update.progress),
                        SessionMessage::Elicitation(prompt) => {
                            questions += 1;
                            let answer = ElicitationAnswer::Accept(serde_json::json!({}));
                            prompt.respond.send(answer.into_result()).unwrap();
                        }
                    }
                }
                (progress, questions)
            };
            let (result, shown) = tokio::join!(running, shown);
            result.unwrap();
            shown
        };
        let sessions = || state.lock().unwrap().sessions;

        assert_eq!(call(false).await, (vec![1.0], 0));
        assert_eq!(call(true).await, (vec![2.0], 0), "only its own progress");
        assert_eq!(state.lock().unwrap().answers, ["decline"]);
        assert_eq!(sessions(), 1);

        assert_eq!(call(true).await, (vec![1.0], 1), "a new session can ask");
        assert_eq!(call(true).await, (vec![1.0], 1));
        assert_eq!(
            state.lock().unwrap().answers,
            ["decline", "accept", "accept"]
        );
        assert_eq!(sessions(), 3, "one session per call from now on");
        server.abort();
    }
}
