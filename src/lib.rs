//! `pcms` — single-binary MCP server.
//!
//! Single binary crate: library modules here, thin binary in `main.rs`.
//! Transport is hand-rolled JSON-RPC 2.0 over axum (NOT the rmcp crate):
//! exact control over stateless JSON responses and `tools/list` schemas,
//! with no session state.

pub mod audit;
pub mod auth;
pub mod cli;
pub mod config;
pub mod keys;
pub mod logging;
pub mod manager;
pub mod mcp;
pub mod process_registry;
pub mod redact;
pub mod safety;
pub mod screen;
pub mod server;
pub mod skills;
pub mod tools;
pub mod tunnel;
pub mod update;

/// MCP server name, also the `/health` `server` field.
pub const SERVER_NAME: &str = "pcms";
/// Server version, reported by `/health` and `system_info`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The 24 tool names in registration order. Kept here (not in
/// `tools`) so `config` can validate `[safety.tools]` names at load
/// without depending on the tools module; a `tools` test pins this
/// list to `tool_defs()`.
pub const TOOL_NAMES: &[&str] = &[
    "shell_exec",
    "read_file",
    "write_file",
    "list_directory",
    "system_info",
    "start_process",
    "get_process_output",
    "kill_process",
    "download_file",
    "take_screenshot",
    "click",
    "move_mouse",
    "type_text",
    "press_key",
    "scroll",
    "search_files",
    "edit_file",
    "file_stat",
    "copy_file",
    "move_file",
    "delete_file",
    "list_processes",
    "get_agent_skills",
    "disk_usage",
];
