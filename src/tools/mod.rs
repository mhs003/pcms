//! MCP tools: one submodule per family. Each handler returns
//! `Ok(ToolOutcome::Dict(dict))` for a tool result dict (including a
//! dict carrying an `"error"` key — the Python shape for almost every tool
//! failure, spec §5) or `Err(ToolError)` for a tool failure that Python
//! raises out of the tool. The MCP layer renders both failure shapes
//! with `isError: true` and the `{"error": ...}` payload unchanged —
//! never a JSON-RPC error. The one case that uses `Err` is `shell_exec`
//! with a spawn failure (spec §5.1/§13 item 25: the `Popen` call sits
//! outside the `try`, so the failure propagates instead of becoming a
//! `{"error": ...}` dict in the tool body).
//!
//! `take_screenshot` is the only non-dict tool (spec §5.10): it returns
//! `ToolOutcome::Screenshot`, rendered by the MCP layer as an image
//! content block plus a JSON text block, with no `structuredContent`.

pub mod download;
pub mod fs;
pub mod input;
pub mod process;
pub mod screen;
pub mod shell;
pub mod system;

use crate::server::AppState;
use serde_json::Value;

/// A tool-level failure. Rendered by the MCP layer as `isError` content
/// carrying `{"error": <message>}`.
#[derive(Debug, Clone)]
pub struct ToolError(pub String);

impl ToolError {
    pub fn not_implemented(name: &str) -> Self {
        Self(format!("{name} is not implemented yet"))
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolError {}

/// What a tool call produces: a structured dict (23 tools) or, for
/// `take_screenshot` only, a JPEG image plus its info block (spec §5.10).
#[derive(Debug, Clone)]
pub enum ToolOutcome {
    Dict(Value),
    Screenshot { jpeg_b64: String, info: Value },
}

pub type ToolResult = Result<ToolOutcome, ToolError>;

/// Shorthand for a successful dict result.
pub fn ok_dict(v: Value) -> ToolResult {
    Ok(ToolOutcome::Dict(v))
}

/// Shorthand for the Python `{"error": ...}` dict result. The payload
/// shape is unchanged, but the MCP layer renders a dict carrying an
/// `"error"` key with `isError: true`.
pub fn err_dict(msg: String) -> ToolResult {
    Ok(ToolOutcome::Dict(serde_json::json!({"error": msg})))
}

/// Map a `std::io::Error` to the Python exception string for it, sanitised
/// (`ClassName: [Errno N] ...: '<path>'` when a path is known). The class
/// names mirror the Python exceptions `open()`/`stat()` raise:
/// `FileNotFoundError`, `PermissionError`, `IsADirectoryError`,
/// `FileExistsError`, falling back to `OSError` for anything else.
pub fn io_error_string(
    redactor: &crate::redact::Redactor,
    e: &std::io::Error,
    path: Option<&str>,
) -> String {
    use std::io::ErrorKind;
    let errno = e.raw_os_error().unwrap_or(0);
    let detail = |what: &str| match path {
        Some(p) => format!("[Errno {errno}] {what}: '{p}'"),
        None => format!("[Errno {errno}] {what}"),
    };
    let (class, msg) = match e.kind() {
        ErrorKind::NotFound => ("FileNotFoundError", detail("No such file or directory")),
        ErrorKind::PermissionDenied => ("PermissionError", detail("Permission denied")),
        ErrorKind::AlreadyExists => ("FileExistsError", detail("File already exists")),
        ErrorKind::IsADirectory => ("IsADirectoryError", detail("Is a directory")),
        _ => ("OSError", e.to_string()),
    };
    redactor.safe_error(class, &msg)
}

/// Convenience accessors for tool arguments (dispatch already validated
/// the required ones, so these only supply defaults for the optional ones).
pub fn arg_str<'a>(args: &'a Value, name: &str, default: &'a str) -> &'a str {
    args.get(name).and_then(|v| v.as_str()).unwrap_or(default)
}

pub fn arg_opt_str<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(|v| v.as_str())
}

pub fn arg_i64(args: &Value, name: &str, default: i64) -> i64 {
    args.get(name).and_then(|v| v.as_i64()).unwrap_or(default)
}

pub fn arg_f64(args: &Value, name: &str, default: f64) -> f64 {
    args.get(name).and_then(|v| v.as_f64()).unwrap_or(default)
}

pub fn arg_bool(args: &Value, name: &str, default: bool) -> bool {
    args.get(name).and_then(|v| v.as_bool()).unwrap_or(default)
}

/// Validate an optional boolean argument: absent/`null` takes the
/// default, a boolean is used as-is, anything else is an error
/// (never silently defaulted).
pub fn arg_bool_checked(args: &Value, name: &str, default: bool) -> Result<bool, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("ValueError: {name} must be a boolean")),
    }
}

/// Validate an optional string argument (`null`/absent = `None`).
pub fn arg_opt_str_checked<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("ValueError: {name} must be a string")),
    }
}

/// Parse `offset`/`limit` pagination arguments. `offset` defaults to
/// 0 and must be a non-negative integer; `limit` defaults to
/// `default_limit` (`None` = no limit) and must be a positive integer
/// no greater than `max_limit` when that is set. Out-of-range values
/// are rejected, never clamped.
pub fn pagination(
    args: &Value,
    default_limit: Option<usize>,
    max_limit: Option<usize>,
) -> Result<(usize, Option<usize>), String> {
    let offset = match args.get("offset") {
        None | Some(Value::Null) => 0usize,
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| "ValueError: offset must be an integer".to_string())?;
            usize::try_from(n).map_err(|_| "ValueError: offset must be >= 0".to_string())?
        }
    };
    let limit = match args.get("limit") {
        None | Some(Value::Null) => default_limit,
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| "ValueError: limit must be an integer".to_string())?;
            if n < 1 {
                return Err("ValueError: limit must be >= 1".to_string());
            }
            let n = n as usize;
            if let Some(max) = max_limit {
                if n > max {
                    return Err(format!("ValueError: limit must be <= {max}, got {n}"));
                }
            }
            Some(n)
        }
    };
    Ok((offset, limit))
}

/// Apply pagination to a collected list, returning the page plus the
/// `next_offset` for the following page (`None` when this page
/// reaches the end of what was collected).
pub fn page<T>(items: Vec<T>, offset: usize, limit: Option<usize>) -> (Vec<T>, Option<usize>) {
    let total = items.len();
    let start = offset.min(total);
    let end = match limit {
        Some(limit) => start.saturating_add(limit).min(total),
        None => total,
    };
    let next_offset = if end < total { Some(end) } else { None };
    let mut items = items;
    let page_items: Vec<T> = items.drain(start..end).collect();
    (page_items, next_offset)
}

// ---- UI argument validation (pure; runs BEFORE the UI lock and
// before any display is touched, so invalid calls fail headless).
// Out-of-range values are rejected, never silently clamped. ----

pub const MAX_CLICKS: i64 = 100;
pub const MAX_MOVE_DURATION_SECS: f64 = 30.0;
pub const MAX_TYPE_INTERVAL_SECS: f64 = 5.0;
pub const MAX_TYPE_TEXT_BYTES: usize = 100 * 1024;
pub const MAX_SCREENSHOT_DELAY_SECS: f64 = 10.0;
pub const MAX_SCROLL_AMOUNT: i64 = 10_000;
/// Per-call deadline for UI blocking work (see
/// [`spawn_blocking_deadline`]).
pub const UI_CALL_DEADLINE_SECS: u64 = 60;

pub fn validate_clicks(clicks: i64) -> Result<(), String> {
    if (1..=MAX_CLICKS).contains(&clicks) {
        Ok(())
    } else {
        Err(format!(
            "ValueError: clicks must be between 1 and {MAX_CLICKS}, got {clicks}"
        ))
    }
}

fn validate_secs(name: &str, value: f64, max: f64) -> Result<(), String> {
    if value.is_finite() && (0.0..=max).contains(&value) {
        Ok(())
    } else {
        Err(format!(
            "ValueError: {name} must be a finite number between 0 and {max}, got {value}"
        ))
    }
}

pub fn validate_move_duration(duration: f64) -> Result<(), String> {
    validate_secs("duration", duration, MAX_MOVE_DURATION_SECS)
}

pub fn validate_type_interval(interval: f64) -> Result<(), String> {
    validate_secs("interval", interval, MAX_TYPE_INTERVAL_SECS)
}

pub fn validate_screenshot_delay(delay: f64) -> Result<(), String> {
    validate_secs("delay", delay, MAX_SCREENSHOT_DELAY_SECS)
}

pub fn validate_type_text(text: &str) -> Result<(), String> {
    if text.len() <= MAX_TYPE_TEXT_BYTES {
        Ok(())
    } else {
        Err(format!(
            "ValueError: text is {} bytes, max {MAX_TYPE_TEXT_BYTES}",
            text.len()
        ))
    }
}

pub fn validate_scroll_amount(amount: i64) -> Result<(), String> {
    if (-MAX_SCROLL_AMOUNT..=MAX_SCROLL_AMOUNT).contains(&amount) {
        Ok(())
    } else {
        Err(format!(
            "ValueError: amount must be between -{MAX_SCROLL_AMOUNT} and {MAX_SCROLL_AMOUNT}, got {amount}"
        ))
    }
}

/// Run UI blocking work with a per-call deadline. On timeout the
/// caller gets an error after [`UI_CALL_DEADLINE_SECS`] s, but a
/// `spawn_blocking` thread cannot be cancelled: the action may still
/// run to completion in the background. Callers move the UI-lock
/// guard into the closure so serialisation is preserved even then.
pub async fn spawn_blocking_deadline<T, F>(what: &str, f: F) -> Result<T, ToolError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match tokio::time::timeout(
        std::time::Duration::from_secs(UI_CALL_DEADLINE_SECS),
        tokio::task::spawn_blocking(f),
    )
    .await
    {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(ToolError(format!("{what} failed: {e}"))),
        Err(_) => Err(ToolError(format!(
            "{what} timed out after {UI_CALL_DEADLINE_SECS}s; the blocking UI action may still be running"
        ))),
    }
}

/// A tool's static definition for `tools/list`.
#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

fn schema(props: Value, required: &[&str]) -> Value {
    serde_json::json!({
        "type": "object",
        "properties": props,
        "required": required,
        "additionalProperties": false,
    })
}

/// All 24 tools in registration order, with JSON schemas
/// matching the Python FastMCP-generated schemas for the function signatures
/// (spec §5). `Optional[X]` parameters render as `anyOf: [X, null]` with a
/// `null` default, as Pydantic v2 generates them; parameters with a
/// non-null default carry that `default`.
pub fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "shell_exec",
            description: "Run a shell command. Returns stdout, stderr, exit_code.\n\ntimeout is capped at max_shell_timeout in conf.toml (default 600s).",
            input_schema: schema(
                serde_json::json!({
                    "command": {"type": "string"},
                    "timeout": {"type": "integer", "default": 30},
                    "working_dir": { "anyOf": [{"type": "string"}, {"type": "null"}], "default": null },
                }),
                &["command"],
            ),
        },
        ToolDef {
            name: "read_file",
            description: "Read a file as text, with base64 fallback for binary files. Pass encoding=\"base64\" to always get base64 content.\n\nFiles larger than max_read_bytes in conf.toml (default 50 MB) are rejected.",
            input_schema: schema(
                serde_json::json!({
                    "path": {"type": "string"},
                    "encoding": {"type": "string", "default": "utf-8"},
                }),
                &["path"],
            ),
        },
        ToolDef {
            name: "write_file",
            description: "Write content to a file. Set base64_encoded=True for binary data.\n\nContent larger than max_write_bytes in conf.toml (default 50 MB) is rejected.",
            input_schema: schema(
                serde_json::json!({
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                    "encoding": {"type": "string", "default": "utf-8"},
                    "base64_encoded": {"type": "boolean", "default": false},
                }),
                &["path", "content"],
            ),
        },
        ToolDef {
            name: "list_directory",
            description: "List files and subdirectories at a path. Optional offset/limit paginate the sorted entries; the result carries count, total, truncated and next_offset.",
            input_schema: schema(
                serde_json::json!({
                    "path": {"type": "string"},
                    "recursive": {"type": "boolean", "default": false},
                    "offset": {"type": "integer", "default": 0, "minimum": 0},
                    "limit": { "anyOf": [{"type": "integer", "minimum": 1}, {"type": "null"}], "default": null },
                }),
                &["path"],
            ),
        },
        ToolDef {
            name: "system_info",
            description: "Return OS, CPU, RAM, and GPU (via nvidia-smi) information.",
            input_schema: schema(serde_json::json!({}), &[]),
        },
        ToolDef {
            name: "start_process",
            description: "Start a long-running command in the background. Returns PID to track it.",
            input_schema: schema(
                serde_json::json!({
                    "command": {"type": "string"},
                    "working_dir": { "anyOf": [{"type": "string"}, {"type": "null"}], "default": null },
                }),
                &["command"],
            ),
        },
        ToolDef {
            name: "get_process_output",
            description: "Get the latest stdout/stderr from a process started with start_process.",
            input_schema: schema(
                serde_json::json!({
                    "pid": {"type": "integer"},
                    "tail_lines": {"type": "integer", "default": 100},
                }),
                &["pid"],
            ),
        },
        ToolDef {
            name: "kill_process",
            description: "Terminate a process by PID.",
            input_schema: schema(
                serde_json::json!({
                    "pid": {"type": "integer"},
                }),
                &["pid"],
            ),
        },
        ToolDef {
            name: "download_file",
            description: "Download a file from a URL to a local path on this machine.",
            input_schema: schema(
                serde_json::json!({
                    "url": {"type": "string"},
                    "destination": {"type": "string"},
                }),
                &["url", "destination"],
            ),
        },
        ToolDef {
            name: "take_screenshot",
            description: "Capture the whole desktop, every monitor, as an image sized for a vision model.",
            input_schema: schema(
                serde_json::json!({
                    "save_path": { "anyOf": [{"type": "string"}, {"type": "null"}], "default": null },
                    "delay": {"type": "number", "default": 0.0, "minimum": 0.0, "maximum": 10.0},
                }),
                &[],
            ),
        },
        ToolDef {
            name: "click",
            description: "Click at (x, y) in take_screenshot's image. button = 'left' | 'right' | 'middle'.",
            input_schema: schema(
                serde_json::json!({
                    "x": {"type": "integer"},
                    "y": {"type": "integer"},
                    "button": {"type": "string", "default": "left"},
                    "clicks": {"type": "integer", "default": 1, "minimum": 1, "maximum": 100},
                }),
                &["x", "y"],
            ),
        },
        ToolDef {
            name: "move_mouse",
            description: "Move the cursor to (x, y) in take_screenshot's image. duration > 0 animates the movement.",
            input_schema: schema(
                serde_json::json!({
                    "x": {"type": "integer"},
                    "y": {"type": "integer"},
                    "duration": {"type": "number", "default": 0.0, "minimum": 0.0, "maximum": 30.0},
                }),
                &["x", "y"],
            ),
        },
        ToolDef {
            name: "type_text",
            description: "Type a string into the focused window, exactly as given. interval = seconds between characters.",
            input_schema: schema(
                serde_json::json!({
                    "text": {"type": "string", "maxLength": 102400},
                    "interval": {"type": "number", "default": 0.01, "minimum": 0.0, "maximum": 5.0},
                }),
                &["text"],
            ),
        },
        ToolDef {
            name: "press_key",
            description: "Press a single key or hotkey combo. Examples: 'enter', 'f11', 'ctrl+c', 'win+d'.",
            input_schema: schema(
                serde_json::json!({
                    "key": {"type": "string"},
                }),
                &["key"],
            ),
        },
        ToolDef {
            name: "scroll",
            description: "Scroll the mouse wheel by amount notches. Positive = up, negative = down.",
            input_schema: schema(
                serde_json::json!({
                    "amount": {"type": "integer", "minimum": -10000, "maximum": 10000},
                    "x": { "anyOf": [{"type": "integer"}, {"type": "null"}], "default": null },
                    "y": { "anyOf": [{"type": "integer"}, {"type": "null"}], "default": null },
                }),
                &["amount"],
            ),
        },
        ToolDef {
            name: "search_files",
            description: "Recursively search under a directory: pattern is a case-sensitive substring of the file name (empty matches every name); optional content additionally requires that substring in the file's text (files over 1 MiB or non-UTF-8 are skipped for content). Results are sorted, capped by max_list_entries/max_list_depth, and paginated with offset/limit (limit max 1000).",
            input_schema: schema(
                serde_json::json!({
                    "path": {"type": "string"},
                    "pattern": {"type": "string"},
                    "content": { "anyOf": [{"type": "string"}, {"type": "null"}], "default": null },
                    "offset": {"type": "integer", "default": 0, "minimum": 0},
                    "limit": {"type": "integer", "default": 100, "minimum": 1, "maximum": 1000},
                }),
                &["path", "pattern"],
            ),
        },
        ToolDef {
            name: "edit_file",
            description: "Replace the single exact occurrence of old_text with new_text in a UTF-8 file, atomically (temp file + rename). Fails when old_text occurs zero times or more than once.",
            input_schema: schema(
                serde_json::json!({
                    "path": {"type": "string"},
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"},
                }),
                &["path", "old_text", "new_text"],
            ),
        },
        ToolDef {
            name: "file_stat",
            description: "Metadata for a path (symlinks are not followed): size, modified/created times, is_dir/is_file/is_symlink, permissions.",
            input_schema: schema(
                serde_json::json!({
                    "path": {"type": "string"},
                }),
                &["path"],
            ),
        },
        ToolDef {
            name: "copy_file",
            description: "Copy a regular file (directories are refused). Refuses to overwrite unless overwrite=true. Size is capped by max_write_bytes.",
            input_schema: schema(
                serde_json::json!({
                    "src": {"type": "string"},
                    "dst": {"type": "string"},
                    "overwrite": {"type": "boolean", "default": false},
                }),
                &["src", "dst"],
            ),
        },
        ToolDef {
            name: "move_file",
            description: "Move a regular file (directories are refused). Refuses to overwrite unless overwrite=true. Cross-filesystem moves fall back to copy+delete.",
            input_schema: schema(
                serde_json::json!({
                    "src": {"type": "string"},
                    "dst": {"type": "string"},
                    "overwrite": {"type": "boolean", "default": false},
                }),
                &["src", "dst"],
            ),
        },
        ToolDef {
            name: "delete_file",
            description: "Delete a file, or a directory when recursive=true. Protected paths (pcms config/state, ~/.ssh, ~/.gnupg, the binary, the home directory) are always refused.",
            input_schema: schema(
                serde_json::json!({
                    "path": {"type": "string"},
                    "recursive": {"type": "boolean", "default": false},
                }),
                &["path"],
            ),
        },
        ToolDef {
            name: "list_processes",
            description: "List running processes (pid, name, cpu_percent, memory_bytes, start_time), sorted by pid, paginated with offset/limit (limit max 1000).",
            input_schema: schema(
                serde_json::json!({
                    "offset": {"type": "integer", "default": 0, "minimum": 0},
                    "limit": {"type": "integer", "default": 100, "minimum": 1, "maximum": 1000},
                }),
                &[],
            ),
        },
        ToolDef {
            name: "get_agent_skills",
            description: "Return the current pcms Agent Skill bundle (pcms/SKILL.md) for this machine, including configuration, CLI, safety posture, and tool-use guidance. The bearer token is never included.",
            input_schema: schema(serde_json::json!({}), &[]),
        },
        ToolDef {
            name: "disk_usage",
            description: "Disk usage per mounted filesystem (mount_point, total/available/used bytes). With path, only the filesystem containing that path.",
            input_schema: schema(
                serde_json::json!({
                    "path": { "anyOf": [{"type": "string"}, {"type": "null"}], "default": null },
                }),
                &[],
            ),
        },
    ]
}

/// Required arguments per tool, for dispatch-level validation:
/// (parameter name, expected JSON type: "string" | "integer" | "number" | "boolean").
pub fn required_args(name: &str) -> &'static [(&'static str, &'static str)] {
    match name {
        "shell_exec" | "start_process" => &[("command", "string")],
        "read_file" => &[("path", "string")],
        "write_file" => &[("path", "string"), ("content", "string")],
        "list_directory" => &[("path", "string")],
        "get_process_output" | "kill_process" => &[("pid", "integer")],
        "download_file" => &[("url", "string"), ("destination", "string")],
        "click" | "move_mouse" => &[("x", "integer"), ("y", "integer")],
        "type_text" => &[("text", "string")],
        "press_key" => &[("key", "string")],
        "scroll" => &[("amount", "integer")],
        "search_files" => &[("path", "string"), ("pattern", "string")],
        "edit_file" => &[
            ("path", "string"),
            ("old_text", "string"),
            ("new_text", "string"),
        ],
        "file_stat" | "delete_file" => &[("path", "string")],
        "copy_file" | "move_file" => &[("src", "string"), ("dst", "string")],
        _ => &[],
    }
}

/// First argument name not in the tool's schema `properties`, if any.
/// Unknown tools have no schema, so they report no unknown argument
/// (dispatch reports the tool itself as unknown).
pub fn unknown_arg(name: &str, args: &Value) -> Option<String> {
    let def = tool_defs().into_iter().find(|d| d.name == name)?;
    let props = def.input_schema.get("properties")?.as_object()?;
    args.as_object()?
        .keys()
        .find(|k| !props.contains_key(k.as_str()))
        .cloned()
}

/// Dispatch a tool call by name. `Ok(None)` for an unknown tool name
/// (the MCP layer turns that into a JSON-RPC error); `Err(message)`
/// for invalid params (an unknown argument), also a JSON-RPC error.
/// The unknown-argument check lives here as well as in the MCP
/// layer's pre-validation so no dispatch path can bypass it.
pub async fn dispatch(
    name: &str,
    args: &Value,
    state: &AppState,
) -> Result<Option<ToolResult>, String> {
    // Safety gate (choke point): a hidden tool is indistinguishable
    // from an unknown one, including for argument errors.
    if tool_defs().iter().any(|d| d.name == name)
        && !crate::safety::tool_allowed(&state.config.safety, name)
    {
        return Ok(None);
    }
    if let Some(arg) = unknown_arg(name, args) {
        return Err(format!("Invalid params: unknown argument '{arg}'"));
    }
    Ok(match name {
        "shell_exec" => Some(shell::run(args, state).await),
        "read_file" => Some(fs::read_file(args, state).await),
        "write_file" => Some(fs::write_file(args, state).await),
        "list_directory" => Some(fs::list_directory(args, state).await),
        "system_info" => Some(system::run(args, state).await),
        "start_process" => Some(process::start_process(args, state).await),
        "get_process_output" => Some(process::get_process_output(args, state).await),
        "kill_process" => Some(process::kill_process(args, state).await),
        "download_file" => Some(download::run(args, state).await),
        "take_screenshot" => Some(screen::take_screenshot(args, state).await),
        "click" => Some(screen::click(args, state).await),
        "move_mouse" => Some(screen::move_mouse(args, state).await),
        "type_text" => Some(input::type_text(args, state).await),
        "press_key" => Some(input::press_key(args, state).await),
        "scroll" => Some(screen::scroll(args, state).await),
        "search_files" => Some(fs::search_files(args, state).await),
        "edit_file" => Some(fs::edit_file(args, state).await),
        "file_stat" => Some(fs::file_stat(args, state).await),
        "copy_file" => Some(fs::copy_file(args, state).await),
        "move_file" => Some(fs::move_file(args, state).await),
        "delete_file" => Some(fs::delete_file(args, state).await),
        "list_processes" => Some(system::list_processes(args, state).await),
        "get_agent_skills" => Some(ok_dict(crate::skills::skill_bundle(Some(&state.config)))),
        "disk_usage" => Some(system::disk_usage(args, state).await),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twenty_four_tools_in_registration_order() {
        let defs = tool_defs();
        assert_eq!(defs.len(), 24);
        let names: Vec<&str> = defs.iter().map(|d| d.name).collect();
        assert_eq!(names, crate::TOOL_NAMES);
        assert_eq!(
            names,
            [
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
            ]
        );
    }

    #[test]
    fn ui_validators_boundaries() {
        assert!(validate_clicks(1).is_ok());
        assert!(validate_clicks(100).is_ok());
        assert!(validate_clicks(0).is_err());
        assert!(validate_clicks(101).is_err());
        assert!(validate_clicks(-1).is_err());
        for (f, max) in [
            (
                validate_move_duration as fn(f64) -> Result<(), String>,
                30.0,
            ),
            (validate_type_interval, 5.0),
            (validate_screenshot_delay, 10.0),
        ] {
            assert!(f(0.0).is_ok());
            assert!(f(max).is_ok());
            assert!(f(-0.1).is_err());
            assert!(f(max + 0.1).is_err());
            assert!(f(f64::NAN).is_err());
            assert!(f(f64::INFINITY).is_err());
            assert!(f(f64::NEG_INFINITY).is_err());
        }
        assert!(validate_type_text(&"x".repeat(MAX_TYPE_TEXT_BYTES)).is_ok());
        assert!(validate_type_text(&"x".repeat(MAX_TYPE_TEXT_BYTES + 1)).is_err());
        assert!(validate_scroll_amount(10_000).is_ok());
        assert!(validate_scroll_amount(-10_000).is_ok());
        assert!(validate_scroll_amount(10_001).is_err());
        assert!(validate_scroll_amount(-10_001).is_err());
    }

    #[test]
    fn unknown_arg_detection() {
        assert_eq!(
            unknown_arg(
                "shell_exec",
                &serde_json::json!({"command": "echo", "bogus": 1})
            )
            .as_deref(),
            Some("bogus")
        );
        assert_eq!(
            unknown_arg("system_info", &serde_json::json!({"x": 1})).as_deref(),
            Some("x")
        );
        // Valid optional arguments pass.
        assert_eq!(
            unknown_arg(
                "shell_exec",
                &serde_json::json!({"command": "echo", "timeout": 5, "working_dir": null})
            ),
            None
        );
        assert_eq!(unknown_arg("system_info", &serde_json::json!({})), None);
        assert_eq!(unknown_arg("nope", &serde_json::json!({"x": 1})), None);
    }

    #[test]
    fn schemas_have_required_and_object_type() {
        for def in tool_defs() {
            assert_eq!(def.input_schema["type"], "object");
            assert!(def.input_schema["required"].is_array());
        }
        let shell = &tool_defs()[0];
        assert_eq!(
            shell.input_schema["required"],
            serde_json::json!(["command"])
        );
        assert_eq!(shell.input_schema["properties"]["timeout"]["default"], 30);
    }

    #[test]
    fn pagination_validation_and_paging() {
        let args = serde_json::json!({});
        assert_eq!(
            pagination(&args, Some(100), Some(1000)).unwrap(),
            (0, Some(100))
        );
        assert_eq!(pagination(&args, None, None).unwrap(), (0, None));
        let args = serde_json::json!({"offset": 5, "limit": 10});
        assert_eq!(
            pagination(&args, Some(100), Some(1000)).unwrap(),
            (5, Some(10))
        );
        for bad in [
            serde_json::json!({"offset": -1}),
            serde_json::json!({"offset": "x"}),
            serde_json::json!({"limit": 0}),
            serde_json::json!({"limit": -3}),
            serde_json::json!({"limit": 1001}),
            serde_json::json!({"limit": 1.5}),
        ] {
            assert!(pagination(&bad, Some(100), Some(1000)).is_err(), "{bad}");
        }
        let (items, next) = page(vec![1, 2, 3, 4, 5], 0, Some(2));
        assert_eq!(items, [1, 2]);
        assert_eq!(next, Some(2));
        let (items, next) = page(vec![1, 2, 3, 4, 5], 4, Some(2));
        assert_eq!(items, [5]);
        assert_eq!(next, None);
        let (items, next) = page(vec![1, 2, 3], 99, Some(2));
        assert!(items.is_empty());
        assert_eq!(next, None);
        let (items, next) = page(vec![1, 2, 3], 1, None);
        assert_eq!(items, [2, 3]);
        assert_eq!(next, None);
    }
}
