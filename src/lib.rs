//! `pc-control-mcp` — Rust remake of `remote-pc-mcp` v0.6.2.
//!
//! Single binary crate: library modules here, thin binary in `main.rs`.
//! Transport is hand-rolled JSON-RPC 2.0 over axum (NOT the rmcp crate):
//! exact control over stateless JSON responses and `tools/list` schemas to
//! match the Python FastMCP server, with no session state.

pub mod auth;
pub mod cli;
pub mod config;
pub mod keys;
pub mod logging;
pub mod mcp;
pub mod process_registry;
pub mod redact;
pub mod screen;
pub mod server;
pub mod tools;

/// MCP server name, also the `/health` `server` field.
pub const SERVER_NAME: &str = "pc-control-mcp";
/// Server version, reported by `/health` and `system_info`.
pub const VERSION: &str = "0.7.0";
