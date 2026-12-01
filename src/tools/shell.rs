//! `shell_exec` — wave 2 implements the body (spec §5.1).
//! Stub for wave 1: wired into dispatch + `tools/list` only.

use crate::server::AppState;
use crate::tools::{ToolError, ToolResult};
use serde_json::Value;

pub async fn run(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("shell_exec"))
}
