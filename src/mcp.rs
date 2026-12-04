//! Hand-rolled JSON-RPC 2.0 over HTTP for `POST /mcp` (spec §1.2).
//!
//! Transport decision (coordinator's, recorded here): hand-rolled JSON-RPC
//! 2.0 over axum, NOT the rmcp crate — exact control over stateless JSON
//! responses and `tools/list` schemas to match the Python FastMCP server,
//! with no session state. Every request is self-contained; responses are
//! single JSON payloads, never SSE streams.
//!
//! Methods: `initialize`, `tools/list`, `tools/call`, `ping`,
//! `notifications/initialized` (accepted, ignored).
//!
//! DECISIONS (spec §13 item 1 — SDK behaviour not pinned by the Python code):
//! * `initialize` echoes the client's `protocolVersion` when present,
//!   else `2024-11-05`; capabilities are `{"tools": {}}`; serverInfo is
//!   `{name: "pcms", version: <Cargo.toml version>}`.
//! * Unknown tool → JSON-RPC error -32602 `Unknown tool: <name>`.
//! * Missing/invalid required argument → JSON-RPC error -32602
//!   `Invalid params: missing or invalid argument '<name>'`; an
//!   argument outside the tool's schema → -32602
//!   `Invalid params: unknown argument '<name>'` (checked both in
//!   pre-validation and at dispatch, so no path bypasses it).
//! * Unknown method → -32601; malformed JSON → -32700 (HTTP 400);
//!   a request with no `method` → -32600.
//! * Tool results are returned as MCP content: dict results as a single
//!   text content block containing the JSON **plus** `structuredContent`
//!   (matching what the Python test harness reads); a tool failure —
//!   including a dict result carrying an `"error"` key — is an
//!   `isError: true` result with the `{"error": ...}` payload unchanged,
//!   NOT a JSON-RPC error.
//! * A `notifications/*` request (no `id`) gets HTTP 202 with an empty body.

use crate::server::AppState;
use crate::tools;
use serde_json::Value;

pub struct RpcResponse {
    pub status: u16,
    pub body: Option<Value>,
}

fn result(id: &Value, result: Value) -> RpcResponse {
    RpcResponse {
        status: 200,
        body: Some(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})),
    }
}

fn error(id: &Value, code: i64, message: String) -> RpcResponse {
    RpcResponse {
        status: 200,
        body: Some(serde_json::json!({
            "jsonrpc": "2.0", "id": id,
            "error": {"code": code, "message": message},
        })),
    }
}

fn arg_type_ok(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        _ => true,
    }
}

/// Dispatch one parsed JSON-RPC request object. `state` is the shared app
/// state (config, redactor, UI lock, registry).
pub async fn dispatch(body: &Value, state: &AppState) -> RpcResponse {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let is_notification = body.get("id").is_none();
    let Some(method) = body.get("method").and_then(|m| m.as_str()) else {
        if is_notification {
            return RpcResponse {
                status: 202,
                body: None,
            };
        }
        return error(&id, -32600, "Invalid Request: missing method".to_string());
    };
    if method.starts_with("notifications/") {
        return RpcResponse {
            status: 202,
            body: None,
        };
    }
    let params = body.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let protocol_version = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05")
                .to_string();
            result(
                &id,
                serde_json::json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": crate::SERVER_NAME, "version": crate::VERSION},
                }),
            )
        }
        "ping" => result(&id, serde_json::json!({})),
        "tools/list" => {
            let list: Vec<Value> = tools::tool_defs()
                .iter()
                .filter(|d| crate::safety::tool_allowed(&state.config.safety, d.name))
                .map(|d| {
                    serde_json::json!({
                        "name": d.name,
                        "description": d.description,
                        "inputSchema": d.input_schema,
                    })
                })
                .collect();
            result(&id, serde_json::json!({"tools": list}))
        }
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            tool_call(&id, &name, &args, state).await
        }
        _ => error(&id, -32601, format!("Method not found: {method}")),
    }
}

/// One `tools/call`, wrapped in the audit log (see `crate::audit`):
/// denied attempts (missing/unknown/hidden tool, invalid params) get
/// a `deny` entry; mutating tools get an intent entry before dispatch
/// and fail closed when it cannot be written; every executed call
/// gets a completion entry with `ok` and `duration_ms`.
async fn tool_call(id: &Value, name: &str, args: &Value, state: &AppState) -> RpcResponse {
    let started = std::time::Instant::now();
    let audit_deny = |state: &AppState| {
        if let Err(e) = state
            .audit
            .append(name, args, "deny", Some(false), 0, &state.redactor)
        {
            tracing::warn!(
                "audit log append failed for denied tool call: {}",
                state.redactor.sanitize_log(&e)
            );
        }
    };
    if name.is_empty() {
        audit_deny(state);
        return error(id, -32602, "Invalid params: missing tool name".to_string());
    }
    let known = tools::tool_defs().iter().any(|d| d.name == name);
    if !known || !crate::safety::tool_allowed(&state.config.safety, name) {
        // Hidden tools are indistinguishable from unknown ones.
        audit_deny(state);
        return error(id, -32602, format!("Unknown tool: {name}"));
    }
    if !args.is_object() {
        audit_deny(state);
        return error(
            id,
            -32602,
            "Invalid params: arguments must be an object".to_string(),
        );
    }
    if let Some(msg) = validate_args(name, args) {
        audit_deny(state);
        return error(id, -32602, msg);
    }
    let mutating = !crate::safety::READ_ONLY_TOOLS.contains(&name);
    if mutating {
        if let Err(e) = state
            .audit
            .append(name, args, "allow", None, 0, &state.redactor)
        {
            // Fail closed: no audit trail, no mutation.
            let msg = format!(
                "audit log unavailable; refusing mutating tool '{name}': {}",
                state.redactor.sanitize_log(&e)
            );
            tracing::error!("{msg}");
            let err_dict = serde_json::json!({"error": msg});
            return result(
                id,
                serde_json::json!({
                    "content": [{"type": "text", "text": serde_json::to_string(&err_dict).unwrap_or_default()}],
                    "structuredContent": err_dict,
                    "isError": true,
                }),
            );
        }
    }
    let (ok, response) = match tools::dispatch(name, args, state).await {
        Err(msg) => (false, error(id, -32602, msg)),
        Ok(None) => (false, error(id, -32602, format!("Unknown tool: {name}"))),
        Ok(Some(Ok(crate::tools::ToolOutcome::Dict(dict)))) => {
            // A dict carrying an "error" key is a tool failure: same
            // payload, but isError must say so.
            let ok = dict.get("error").is_none();
            (
                ok,
                result(
                    id,
                    serde_json::json!({
                        "content": [{"type": "text", "text": serde_json::to_string(&dict).unwrap_or_default()}],
                        "structuredContent": dict,
                        "isError": !ok,
                    }),
                ),
            )
        }
        // take_screenshot (spec §5.10): one JPEG image block + one
        // JSON text block, no structuredContent (structured_output=False).
        Ok(Some(Ok(crate::tools::ToolOutcome::Screenshot { jpeg_b64, info }))) => (
            true,
            result(
                id,
                serde_json::json!({
                    "content": [
                        {"type": "image", "data": jpeg_b64, "mimeType": "image/jpeg"},
                        {"type": "text", "text": serde_json::to_string(&info).unwrap_or_default()},
                    ],
                    "isError": false,
                }),
            ),
        ),
        Ok(Some(Err(e))) => {
            let err_dict = serde_json::json!({"error": e.0});
            (
                false,
                result(
                    id,
                    serde_json::json!({
                        "content": [{"type": "text", "text": serde_json::to_string(&err_dict).unwrap_or_default()}],
                        "structuredContent": err_dict,
                        "isError": true,
                    }),
                ),
            )
        }
    };
    if let Err(e) = state.audit.append(
        name,
        args,
        "allow",
        Some(ok),
        started.elapsed().as_millis() as u64,
        &state.redactor,
    ) {
        // The call already ran (mutating) or is a read (fail open):
        // surface the audit failure in the server log either way.
        tracing::warn!(
            "audit log append failed after tool call: {}",
            state.redactor.sanitize_log(&e)
        );
    }
    response
}

/// Validate required arguments for a tool before dispatch. Returns an
/// error message on the first missing/invalid argument.
fn validate_args(name: &str, args: &Value) -> Option<String> {
    if let Some(arg) = tools::unknown_arg(name, args) {
        return Some(format!("Invalid params: unknown argument '{arg}'"));
    }
    let obj = args.as_object()?;
    for (param, expected) in tools::required_args(name) {
        match obj.get(*param) {
            Some(v) if arg_type_ok(v, expected) => {}
            _ => {
                return Some(format!(
                    "Invalid params: missing or invalid argument '{param}'"
                ));
            }
        }
    }
    None
}

/// Entry point for the HTTP handler: parse the raw body, dispatch, and
/// return the HTTP status + JSON body. `None` body means an empty response.
pub async fn handle_raw(body_bytes: &[u8], state: &AppState) -> (u16, Option<Value>) {
    let parsed: Value = match serde_json::from_slice(body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return (
                400,
                Some(serde_json::json!({
                    "jsonrpc": "2.0", "id": null,
                    "error": {"code": -32700, "message": "Parse error"},
                })),
            );
        }
    };
    if !parsed.is_object() {
        return (
            400,
            Some(serde_json::json!({
                "jsonrpc": "2.0", "id": null,
                "error": {"code": -32600, "message": "Invalid Request"},
            })),
        );
    }
    let resp = dispatch(&parsed, state).await;
    (resp.status, resp.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::process_registry::ProcessRegistry;
    use crate::redact::Redactor;
    use std::sync::Arc;

    fn test_state() -> AppState {
        let dir = std::env::temp_dir().join("pc-mcp-mcp-test");
        let _ = std::fs::create_dir_all(&dir);
        AppState {
            config: Arc::new(Config {
                token: "0123456789abcdef0123456789abcdef".to_string(),
                host: "127.0.0.1".to_string(),
                port: 18765,
                allowed_hosts: vec![],
                max_shell_timeout: 600,
                max_read_bytes: 50 * 1024 * 1024,
                max_write_bytes: 50 * 1024 * 1024,
                max_download_bytes: 2 * 1024 * 1024 * 1024,
                max_shell_output_bytes: 1024 * 1024,
                max_process_output_bytes: 1024 * 1024,
                auth_failure_limit: 20,
                max_concurrent_requests: 32,
                screen_max_edge: 1568,
                screen_max_pixels: 1_150_000,
                max_list_entries: 10_000,
                max_list_depth: 32,
                safety: Default::default(),
                tunnel: Default::default(),
                config_dir: dir.clone(),
                state_dir: dir.join("state"),
                home_dir: "/home/test".into(),
            }),
            redactor: Arc::new(Redactor::new(
                "/home/test",
                dir.to_str().unwrap(),
                "0123456789abcdef0123456789abcdef",
            )),
            ui_lock: Arc::new(tokio::sync::Mutex::new(())),
            registry: Arc::new(tokio::sync::Mutex::new(ProcessRegistry::load(
                &dir.join("state"),
            ))),
            auth_limiter: Arc::new(crate::auth::FailedAuthLimiter::new(
                20,
                crate::auth::AUTH_FAILURE_WINDOW,
            )),
            request_semaphore: Arc::new(tokio::sync::Semaphore::new(32)),
            audit: Arc::new(crate::audit::AuditLog::new(
                &dir.join("state").join("audit.log"),
                true,
            )),
            tunnel_hostname: std::sync::Arc::new(std::sync::RwLock::new(None)),
        }
    }

    #[tokio::test]
    async fn initialize_echoes_protocol_version() {
        let state = test_state();
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}},
        });
        let r = dispatch(&body, &state).await;
        let result = &r.body.unwrap()["result"];
        assert_eq!(result["protocolVersion"], "2024-11-05");
        assert_eq!(result["serverInfo"]["name"], "pcms");
        assert_eq!(result["serverInfo"]["version"], crate::VERSION);
        assert_eq!(result["capabilities"], serde_json::json!({"tools": {}}));
    }

    #[tokio::test]
    async fn tools_list_has_twenty_four() {
        let state = test_state();
        let body = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let r = dispatch(&body, &state).await;
        assert_eq!(
            r.body.unwrap()["result"]["tools"].as_array().unwrap().len(),
            24
        );
    }

    #[tokio::test]
    async fn unknown_tool_is_rpc_error() {
        let state = test_state();
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "nope", "arguments": {}},
        });
        let r = dispatch(&body, &state).await;
        assert_eq!(r.body.unwrap()["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn shell_exec_tool_call_returns_structured_content() {
        let state = test_state();
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "shell_exec", "arguments": {"command": "echo hi"}},
        });
        let r = dispatch(&body, &state).await;
        let result = &r.body.unwrap()["result"];
        assert_eq!(result["isError"], false);
        assert!(result["structuredContent"]["stdout"]
            .as_str()
            .unwrap()
            .contains("hi"));
    }

    #[tokio::test]
    async fn unknown_method_is_rpc_error() {
        let state = test_state();
        let body = serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "resources/list"});
        let r = dispatch(&body, &state).await;
        assert_eq!(r.body.unwrap()["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn notification_returns_202_empty() {
        let state = test_state();
        let body = serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let r = dispatch(&body, &state).await;
        assert_eq!(r.status, 202);
        assert!(r.body.is_none());
    }

    #[tokio::test]
    async fn missing_required_arg_is_rpc_error() {
        let state = test_state();
        let (status, body) = handle_raw(
            br#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"shell_exec","arguments":{}}}"#,
            &state,
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body.unwrap()["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn unknown_argument_is_rpc_error() {
        let state = test_state();
        for (name, args) in [
            (
                "shell_exec",
                serde_json::json!({"command": "echo hi", "bogus": 1}),
            ),
            ("system_info", serde_json::json!({"x": 1})),
        ] {
            let body = serde_json::json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {"name": name, "arguments": args},
            });
            // Via handle_raw (pre-validation) ...
            let raw = serde_json::to_vec(&body).unwrap();
            let (_, resp) = handle_raw(&raw, &state).await;
            let resp = resp.unwrap();
            assert_eq!(resp["error"]["code"], -32602, "{name}: {resp}");
            assert!(
                resp["error"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("Invalid params: unknown argument '"),
                "{name}: {resp}"
            );
            // ... and via dispatch directly (no bypass).
            let r = dispatch(&body, &state).await;
            assert_eq!(r.body.unwrap()["error"]["code"], -32602);
        }
        // Valid optional arguments still pass.
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 8, "method": "tools/call",
            "params": {"name": "shell_exec", "arguments": {"command": "echo hi", "timeout": 5, "working_dir": null}},
        });
        let r = dispatch(&body, &state).await;
        assert_eq!(r.body.unwrap()["result"]["isError"], false);
    }

    #[tokio::test]
    async fn error_dict_result_is_is_error_with_payload_unchanged() {
        let state = test_state();
        // Missing-file read: an {"error": ...} dict from the tool.
        let missing = std::env::temp_dir().join("pcms-no-such-file-xyzzy.txt");
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": {"name": "read_file", "arguments": {"path": missing.to_string_lossy()}},
        });
        let r = dispatch(&body, &state).await;
        let result = &r.body.unwrap()["result"];
        assert_eq!(result["isError"], true, "{result}");
        let err = result["structuredContent"]["error"].as_str().unwrap();
        assert!(err.contains("Not found"), "{err}");
        // Payload unchanged: text block is the same JSON dict.
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["structuredContent"]);
    }

    #[tokio::test]
    async fn blocked_download_is_is_error() {
        let state = test_state();
        // Private/loopback download targets are blocked by default.
        let dest = std::env::temp_dir().join("pcms-blocked-download-xyzzy.bin");
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": {"name": "download_file", "arguments": {
                "url": "http://127.0.0.1:9/file",
                "destination": dest.to_string_lossy(),
            }},
        });
        let r = dispatch(&body, &state).await;
        let result = &r.body.unwrap()["result"];
        assert_eq!(result["isError"], true, "{result}");
        assert!(result["structuredContent"]["error"].as_str().is_some());
        assert!(!dest.exists());
    }

    #[tokio::test]
    async fn successful_dict_result_is_not_is_error() {
        let state = test_state();
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 12, "method": "tools/call",
            "params": {"name": "shell_exec", "arguments": {"command": "echo hi"}},
        });
        let r = dispatch(&body, &state).await;
        let result = &r.body.unwrap()["result"];
        assert_eq!(result["isError"], false, "{result}");
        assert!(result["structuredContent"].get("error").is_none());
    }

    #[tokio::test]
    async fn malformed_json_is_parse_error() {
        let state = test_state();
        let (status, body) = handle_raw(b"{not json", &state).await;
        assert_eq!(status, 400);
        assert_eq!(body.unwrap()["error"]["code"], -32700);
    }
}
