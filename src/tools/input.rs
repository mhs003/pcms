//! `type_text` / `press_key` — wave 2 implements the bodies
//! (spec §5.14–§5.15). Stubs for wave 1.
//!
//! The pure event builders are already ported in `crate::keys`; wave 2
//! wires them to `keys::send` on Windows and to `enigo` elsewhere, under
//! the shared UI lock.

use crate::server::AppState;
use crate::tools::{ToolError, ToolResult};
use serde_json::Value;

pub async fn type_text(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("type_text"))
}

pub async fn press_key(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("press_key"))
}
