//! `take_screenshot` / `click` / `move_mouse` / `scroll` — wave 2
//! implements the bodies (spec §5.10–§5.13, §5.16). Stubs for wave 1.
//!
//! Coordinate mapping itself is pure and already ported in
//! `crate::screen`; these handlers will call it via the live desktop
//! geometry in wave 2.

use crate::server::AppState;
use crate::tools::{ToolError, ToolResult};
use serde_json::Value;

pub async fn take_screenshot(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("take_screenshot"))
}

pub async fn click(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("click"))
}

pub async fn move_mouse(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("move_mouse"))
}

pub async fn scroll(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("scroll"))
}
