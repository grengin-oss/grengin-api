// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

//! QuickJS-NG sandbox for the experimental `run_js` tool. The API binary runs `child_main` in a
//! separate process (`--js-sandbox`); the parent serves modules and enforces OS limits.

pub mod child;
pub mod lockdown;
pub mod protocol;
pub mod resolve;

/// argv[1] that turns the API binary into a one-shot sandbox child.
pub const CHILD_FLAG: &str = "--js-sandbox";

pub use lockdown::LOCKDOWN_FAILED;

pub use child::{ENGINE_THREAD_STACK, ModuleHost, child_main, mime_for, run, sanitize_file_name};
