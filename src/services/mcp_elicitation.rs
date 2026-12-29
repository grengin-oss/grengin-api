// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

// Relays prompts and progress only to the chat call that owns this MCP connection.
use rmcp::ErrorData as McpError;
use rmcp::handler::client::ClientHandler;
use rmcp::model::{
    ClientConfig, ClientRequest, ElicitRequestParams, ElicitResult, ElicitationAction,
    ElicitationCapability, FormElicitationCapability, GetExtensions, GetMeta, JsonRpcMessage,
    ProgressNotificationParam, ProgressToken, RequestId, UrlElicitationCapability,
};
use rmcp::service::{
    InboundStreamOrigin, NotificationContext, RequestContext, RoleClient, RxJsonRpcMessage,
    TxJsonRpcMessage,
};
use rmcp::transport::Transport;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub enum ElicitationAnswer {
    Accept(serde_json::Value),
    Decline,
    Cancel,
}

impl ElicitationAnswer {
    pub fn into_result(self) -> ElicitResult {
        match self {
            ElicitationAnswer::Accept(content) => {
                ElicitResult::new(ElicitationAction::Accept).with_content(content)
            }
            ElicitationAnswer::Decline => ElicitResult::new(ElicitationAction::Decline),
            ElicitationAnswer::Cancel => ElicitResult::new(ElicitationAction::Cancel),
        }
    }
}

pub struct ElicitationRequest {
    pub params: ElicitRequestParams,
    pub respond: oneshot::Sender<ElicitResult>,
}

#[derive(Clone, Debug)]
pub struct ProgressUpdate {
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
}

pub enum SessionMessage {
    Elicitation(ElicitationRequest),
    Progress(ProgressUpdate),
}

// The chat a tool call runs in, and where that call's prompts and progress go.
pub struct ChatSession {
    pub conversation_id: Uuid,
    pub sink: mpsc::Sender<SessionMessage>,
}

type Sink = mpsc::Sender<SessionMessage>;

// Sessions shared between users have no route, so a server can never ask through one. A chat's own
// session is reused by its later calls, so a message is relayed only when it names the running one.
#[derive(Clone, Default)]
pub struct ElicitationRelay {
    route: Option<Arc<ChatRoute>>,
}

struct ChatRoute {
    running: Mutex<RunningCall>,
    asks_unlabelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct RunningCall {
    sink: Option<Sink>,
    requests: Vec<RequestId>,
    progress_tokens: Vec<ProgressToken>,
    is_first: bool,
    seen_any: bool,
}

impl ElicitationRelay {
    // `asks_unlabelled` is set once the server asks something without saying which call it is for.
    pub fn for_chat(asks_unlabelled: Arc<AtomicBool>) -> Self {
        Self {
            route: Some(Arc::new(ChatRoute {
                running: Mutex::default(),
                asks_unlabelled,
            })),
        }
    }

    pub fn begin_call(&self, sink: Sink) {
        self.with_running(|call| {
            *call = RunningCall {
                sink: Some(sink),
                is_first: !call.seen_any,
                seen_any: true,
                ..RunningCall::default()
            }
        });
    }

    pub fn end_call(&self) {
        self.with_running(|call| call.sink = None);
    }

    pub fn track<T>(&self, transport: T) -> CallTracker<T> {
        CallTracker {
            relay: self.clone(),
            transport,
        }
    }

    fn with_running<R>(&self, act: impl FnOnce(&mut RunningCall) -> R) -> Option<R> {
        let mut call = self.route.as_ref()?.running.lock().ok()?;
        Some(act(&mut call))
    }

    fn sink_for_question(&self, origin: Option<&InboundStreamOrigin>) -> Option<Sink> {
        let route = self.route.as_ref()?;
        if matches!(origin, Some(InboundStreamOrigin::Unassociated)) {
            route.asks_unlabelled.store(true, Ordering::Relaxed);
        }
        self.with_running(|call| {
            let belongs = match origin {
                // Everything off the wire is labelled, so this is the running call's own input round.
                None => true,
                Some(InboundStreamOrigin::OutboundRequest(id)) => call.requests.contains(id),
                // Only a session's first call has no earlier one the question could come from.
                Some(InboundStreamOrigin::Unassociated) => call.is_first,
            };
            call.sink.clone().filter(|_| belongs)
        })?
    }

    async fn elicit(
        &self,
        params: ElicitRequestParams,
        origin: Option<&InboundStreamOrigin>,
    ) -> ElicitResult {
        let declined = || ElicitResult::new(ElicitationAction::Decline);
        let Some(sink) = self.sink_for_question(origin) else {
            return declined();
        };
        let url_mode = match &params {
            ElicitRequestParams::UrlElicitationParams { url, .. } if safe_prompt_url(url) => true,
            ElicitRequestParams::UrlElicitationParams { .. } => return declined(),
            _ => false,
        };
        let (respond, answer) = oneshot::channel();
        if sink
            .send(SessionMessage::Elicitation(ElicitationRequest {
                params,
                respond,
            }))
            .await
            .is_err()
        {
            return declined();
        }
        // Holding the sender would keep the call's channel open after the call has ended.
        drop(sink);
        let mut result = answer.await.unwrap_or_else(|_| declined());
        if url_mode {
            // The user supplies information on the connector's HTTPS page, never in this result.
            result.content = None;
        }
        result
    }

    fn report_progress(&self, params: ProgressNotificationParam) {
        self.with_running(|call| {
            if let Some(sink) = &call.sink
                && call.progress_tokens.contains(&params.progress_token)
            {
                let _ = sink.try_send(SessionMessage::Progress(ProgressUpdate {
                    progress: params.progress,
                    total: params.total,
                    message: params.message,
                }));
            }
        });
    }
}

// Notes each tool call's request ID and progress token before the server can see the call.
pub struct CallTracker<T> {
    relay: ElicitationRelay,
    transport: T,
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for CallTracker<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        if let JsonRpcMessage::Request(message) = &item
            && matches!(message.request, ClientRequest::CallToolRequest(_))
        {
            self.relay.with_running(|call| {
                call.requests.push(message.id.clone());
                call.progress_tokens
                    .extend(message.request.get_meta().get_progress_token());
            });
        }
        self.transport.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        let mut item = self.transport.receive().await?;
        if let JsonRpcMessage::Request(message) = &mut item {
            let labels = message.request.extensions_mut();
            if labels.get::<InboundStreamOrigin>().is_none() {
                labels.insert(InboundStreamOrigin::Unassociated);
            }
        }
        Some(item)
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.transport.close().await
    }
}

fn safe_prompt_url(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

impl ClientHandler for ElicitationRelay {
    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, McpError> {
        Ok(self.elicit(request, context.extensions.get()).await)
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.report_progress(params);
    }

    fn get_info(&self) -> ClientConfig {
        let mut config = ClientConfig::default();
        if self.route.is_some() {
            config.capabilities.elicitation = Some(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new())
                    .with_url(UrlElicitationCapability::new()),
            );
        }
        config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ElicitationSchema;

    fn form_params() -> ElicitRequestParams {
        ElicitRequestParams::FormElicitationParams {
            meta: None,
            message: "Pick a channel".to_string(),
            requested_schema: serde_json::from_value::<ElicitationSchema>(
                serde_json::json!({"type": "object", "properties": {}}),
            )
            .expect("valid elicitation schema"),
        }
    }

    #[test]
    fn answers_map_to_elicit_results() {
        assert_eq!(
            ElicitationAnswer::Accept(serde_json::json!({"channel": "general"}))
                .into_result()
                .action,
            ElicitationAction::Accept
        );
        assert_eq!(
            ElicitationAnswer::Decline.into_result().action,
            ElicitationAction::Decline
        );
        assert_eq!(
            ElicitationAnswer::Cancel.into_result().action,
            ElicitationAction::Cancel
        );
    }

    #[tokio::test]
    async fn a_waiting_question_does_not_block_or_reach_another_call() {
        let (first_tx, mut first_rx) = mpsc::channel(1);
        let (second_tx, mut second_rx) = mpsc::channel(1);
        let first = ElicitationRelay::for_chat(Arc::default());
        first.begin_call(first_tx);
        let second = ElicitationRelay::for_chat(Arc::default());
        second.begin_call(second_tx);
        let first_call = tokio::spawn(async move { first.elicit(form_params(), None).await });
        let SessionMessage::Elicitation(first_prompt) = first_rx.recv().await.unwrap() else {
            panic!("expected first question");
        };
        let second_call = tokio::spawn(async move { second.elicit(form_params(), None).await });
        let SessionMessage::Elicitation(second_prompt) = second_rx.recv().await.unwrap() else {
            panic!("expected second question");
        };
        second_prompt
            .respond
            .send(ElicitResult::new(ElicitationAction::Accept))
            .unwrap();
        assert_eq!(second_call.await.unwrap().action, ElicitationAction::Accept);
        assert!(second_rx.try_recv().is_err());
        assert!(!first_call.is_finished());
        drop(first_prompt);
        assert_eq!(first_call.await.unwrap().action, ElicitationAction::Decline);
    }

    #[tokio::test]
    async fn a_shared_or_idle_session_never_asks_the_user() {
        for relay in [
            ElicitationRelay::default(),
            ElicitationRelay::for_chat(Arc::default()),
        ] {
            assert_eq!(
                relay.elicit(form_params(), None).await.action,
                ElicitationAction::Decline
            );
        }
        assert!(
            ElicitationRelay::default()
                .get_info()
                .capabilities
                .elicitation
                .is_none()
        );
    }

    #[test]
    fn a_question_is_relayed_only_to_the_call_it_names() {
        let asks_unlabelled = Arc::new(AtomicBool::new(false));
        let relay = ElicitationRelay::for_chat(asks_unlabelled.clone());
        let begin = |id: i64| {
            relay.begin_call(mpsc::channel(1).0);
            relay.with_running(|call| call.requests.push(RequestId::Number(id)));
        };
        let reaches =
            |origin: InboundStreamOrigin| relay.sink_for_question(Some(&origin)).is_some();
        let from = |id: i64| InboundStreamOrigin::OutboundRequest(RequestId::Number(id));

        begin(1);
        assert!(reaches(from(1)));
        assert!(!reaches(from(2)));
        assert!(!asks_unlabelled.load(Ordering::Relaxed));
        assert!(reaches(InboundStreamOrigin::Unassociated));
        assert!(asks_unlabelled.load(Ordering::Relaxed));
        relay.end_call();
        assert!(!reaches(from(1)));

        begin(2);
        assert!(reaches(from(2)));
        assert!(!reaches(from(1)), "a late question from the earlier call");
        assert!(!reaches(InboundStreamOrigin::Unassociated));
    }

    #[test]
    fn browser_links_require_an_absolute_https_url_without_credentials() {
        assert!(safe_prompt_url("https://connector.example/setup"));
        for unsafe_url in [
            "javascript:",
            "http://connector.example",
            "//connector.example",
            "https://user@connector.example",
        ] {
            assert!(!safe_prompt_url(unsafe_url));
        }
    }
}
