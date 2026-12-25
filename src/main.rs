// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

use crate::app::init_app;
use anyhow::Error;

pub mod app;
pub mod auth;
pub mod config;
pub mod database;
pub mod docs;
pub mod dto;
pub mod error;
pub mod handlers;
pub mod middleware;
pub mod models;
pub mod routes;
pub mod services;
pub mod state;
pub mod utils;

fn main() -> Result<(), Error> {
    services::memory_budget::return_large_buffers_when_freed();
    if let Some(kind) = services::document_text::requested_child() {
        services::document_text::child_main(kind);
    }
    // The code sandbox re-runs this binary as a one-shot child; it must start no runtime or app.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == js_sandbox::CHILD_FLAG)
    {
        std::process::exit(js_sandbox::child_main());
    }
    serve()
}

#[tokio::main]
async fn serve() -> Result<(), Error> {
    init_app().await?;
    Ok(())
}
