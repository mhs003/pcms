//! `read_file` / `write_file` / `list_directory` — wave 2 implements the
//! bodies (spec §5.2–§5.4). Stubs for wave 1.

use crate::server::AppState;
use crate::tools::{ToolError, ToolResult};
use serde_json::Value;

pub async fn read_file(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("read_file"))
}

pub async fn write_file(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("write_file"))
}

pub async fn list_directory(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("list_directory"))
}
