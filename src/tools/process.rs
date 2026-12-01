//! `start_process` / `get_process_output` / `kill_process` — wave 2
//! implements the bodies (spec §5.6–§5.8). Stubs for wave 1.
//!
//! The registry itself lives in `crate::process_registry`; the in-memory
//! child handles (needed for exit codes) will live here in wave 2.

use crate::server::AppState;
use crate::tools::{ToolError, ToolResult};
use serde_json::Value;

pub async fn start_process(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("start_process"))
}

pub async fn get_process_output(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("get_process_output"))
}

pub async fn kill_process(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("kill_process"))
}
