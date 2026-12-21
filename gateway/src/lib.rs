//! `rd-mcp` library
//! and the MCP stdio mode (`--mcp`) that exposes the same manager as tools.
//! The binary entry point is `src/main.rs`; `src/bin/mock_headless_client.rs` is a test double.

pub mod agent_helpers;
pub mod cli;
pub mod client;
pub mod config;
pub mod decision;
pub mod devices;
pub mod devices_tui;
pub mod error;
pub mod http;
pub mod image_util;
pub mod lease;
pub mod mcp;
pub mod manager;
pub mod metrics;
pub mod ocr;
pub mod policy;
pub mod recording;
pub mod rustdesk_api;
pub mod session;
pub mod state_store;
pub mod step_trace;
pub mod timeutil;
pub mod tls;
pub mod wol;

/// Use in tests and by `main`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
