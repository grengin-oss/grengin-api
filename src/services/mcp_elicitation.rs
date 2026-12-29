// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

// Relays prompts and progress only to the chat call that owns this MCP connection.
use rmcp::ErrorData as McpError;
use rmcp::handler::client::ClientHandler;
use rmcp::model::{
    ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability,
    FormElicitationCapability, ProgressNotificationParam, UrlElicitationCapability,
};
use rmcp::service::{NotificationContext, RequestContext, RoleClient};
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

type Route = Arc<Mutex<Option<mpsc::Sender<SessionMessage>>>>;

// Sessions shared between users have no route, so a server can never ask through one. A chat's own
// session routes to whichever of its calls is running, because not every MCP server says which
// request a prompt belongs to.
#[derive(Clone, Default)]
pub struct ElicitationRelay {
    route: Option<Route>,
}

impl ElicitationRelay {
    pub fn for_chat() -> Self {
        Self {
            route: Some(Route::default()),
        }
    }

    pub fn set_sink(&self, sink: Option<mpsc::Sender<SessionMessage>>) {
        if let Some(mut current) = self.route.as_ref().and_then(|route| route.lock().ok()) {
            *current = sink;
        }
    }

    fn sink(&self) -> Option<mpsc::Sender<SessionMessage>> {
        self.route.as_ref()?.lock().ok()?.clone()
    }

    async fn elicit(&self, params: ElicitRequestParams) -> ElicitResult {
        let declined = || ElicitResult::new(ElicitationAction::Decline);
        let Some(sink) = self.sink() else {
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

    fn report_progress(&self, update: ProgressUpdate) {
        if let Some(sink) = self.sink() {
            let _ = sink.try_send(SessionMessage::Progress(update));
        }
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
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, McpError> {
        Ok(self.elicit(request).await)
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.report_progress(ProgressUpdate {
            progress: params.progress,
            total: params.total,
            message: params.message,
        });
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
        let first = ElicitationRelay::for_chat();
        first.set_sink(Some(first_tx));
        let second = ElicitationRelay::for_chat();
        second.set_sink(Some(second_tx));
        let first_call = tokio::spawn(async move { first.elicit(form_params()).await });
        let SessionMessage::Elicitation(first_prompt) = first_rx.recv().await.unwrap() else {
            panic!("expected first question");
        };
        let second_call = tokio::spawn(async move { second.elicit(form_params()).await });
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
        for relay in [ElicitationRelay::default(), ElicitationRelay::for_chat()] {
            assert_eq!(
                relay.elicit(form_params()).await.action,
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
