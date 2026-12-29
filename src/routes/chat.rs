// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::{
    auth::claims::Claims,
    handlers::{
        chat::{delete_chat_by_id, get_chat_by_id, get_chats, update_chat_by_id},
        chat_stream::{
            cancel_chat_stream, decide_tool_approval, handle_chat_stream, respond_tool_elicitation,
            resume_chat_stream,
        },
    },
    state::SharedState,
};
use axum::{
    Router,
    middleware::from_extractor,
    routing::{delete, get, post},
};

pub fn chat_routes() -> Router<SharedState> {
    Router::new()
        .route("/chat/stream", post(handle_chat_stream))
        .route("/chat/stream/{chat_id}", post(handle_chat_stream))
        .route("/chat/stream/{message_id}/cancel", post(cancel_chat_stream))
        .route(
            "/chat/stream/{message_id}/tool-decision",
            post(decide_tool_approval),
        )
        .route(
            "/chat/stream/{message_id}/elicitation",
            post(respond_tool_elicitation),
        )
        .route("/chat/stream/{message_id}/events", get(resume_chat_stream))
        .route("/chat", get(get_chats))
        .route(
            "/chat/{chat_id}",
            delete(delete_chat_by_id)
                .get(get_chat_by_id)
                .put(update_chat_by_id),
        )
        .route_layer(from_extractor::<Claims>())
}
