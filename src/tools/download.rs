//! `download_file` — wave 2 implements the body (spec §5.9).
//! Stub for wave 1: wired into dispatch + `tools/list` only.
//! (`reqwest` with rustls is already a dependency so the dep tree is settled.)

use crate::server::AppState;
use crate::tools::{ToolError, ToolResult};
use serde_json::Value;

pub async fn run(_args: &Value, _state: &AppState) -> ToolResult {
    Err(ToolError::not_implemented("download_file"))
}
