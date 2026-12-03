//! Garbage / fuzz-style tests: arbitrary bytes, arbitrary JSON,
//! mutations of valid requests, garbage tool arguments for all 24
//! tools, and garbage TOML. The contract under test is narrow and
//! absolute: never panic, always answer with a well-formed JSON-RPC
//! 2.0 envelope (or 202), and never execute a side effect from
//! invalid arguments.
//!
//! Side-effect whitelist: mutating tools are only ever called with
//! invalid arguments (wrong types, missing/unknown args, protected
//! or nonexistent scratch paths, out-of-range UI values, a rejected
//! download URL scheme, an untracked kill PID). The only tools
//! executed with valid arguments are read-class tools against
//! scratch paths. No valid screenshot/shell/download/write/kill
//! call is made anywhere in this file.

mod common;

use pcms::config::{load_from, rotate_token_in_file};
use pcms::mcp::{dispatch, handle_raw};
use pcms::server::AppState;
use proptest::prelude::*;
use serde_json::{json, Value};
use std::path::PathBuf;

fn assert_envelope(status: u16, body: &Option<Value>) {
    assert!(
        matches!(status, 200 | 202 | 400),
        "unexpected status {status}: {body:?}"
    );
    if status == 202 {
        assert!(body.is_none(), "202 must have an empty body");
    }
    if let Some(body) = body {
        assert_eq!(body["jsonrpc"], "2.0", "envelope: {body}");
    }
}

/// Recursive arbitrary-JSON strategy (bounded depth/size).
fn any_json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| json!(n)),
        (-1e9f64..1e9).prop_map(|n| json!(n)),
        ".{0,32}".prop_map(Value::String),
    ];
    leaf.prop_recursive(4, 48, 8, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..8).prop_map(Value::Array),
            proptest::collection::hash_map(".{0,16}", inner, 0..8)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

proptest! {
    /// Arbitrary bytes to the raw entry point: a JSON-RPC envelope
    /// or 202, never a panic. (Random bytes forming a valid
    /// mutating tools/call is not a realistic generator outcome;
    /// the deterministic table below covers dispatch safety.)
    #[test]
    fn handle_raw_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..2048)) {
        let (state, root) = common::make_state("garbage-bytes");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (status, body) = rt.block_on(handle_raw(&bytes, &state));
        assert_envelope(status, &body);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Arbitrary JSON values (any shape, any nesting within the
    /// bound) — except a literal tools/call, which is covered by
    /// the whitelist table below.
    #[test]
    fn handle_raw_arbitrary_json(value in any_json()) {
        prop_assume!(value.get("method").and_then(|m| m.as_str()) != Some("tools/call"));
        let (state, root) = common::make_state("garbage-json");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let bytes = serde_json::to_vec(&value).unwrap();
        let (status, body) = rt.block_on(handle_raw(&bytes, &state));
        assert_envelope(status, &body);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Unknown tool names with arbitrary argument objects never
    /// execute anything and always get the unknown-tool error.
    #[test]
    fn dispatch_unknown_tool_garbage_args(
        name in "[a-z_]{1,24}",
        args in any_json(),
    ) {
        prop_assume!(!pcms::TOOL_NAMES.contains(&name.as_str()));
        let (state, root) = common::make_state("garbage-unknown");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args},
        });
        let resp = rt.block_on(dispatch(&body, &state));
        prop_assert_eq!(resp.status, 200);
        let body = resp.body.unwrap();
        prop_assert_eq!(&body["jsonrpc"], "2.0");
        prop_assert_eq!(body["error"]["code"].as_i64(), Some(-32602));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Arbitrary TOML bytes: load_from never panics (Ok or Err).
    #[test]
    fn load_from_arbitrary_bytes(bytes in proptest::collection::vec(any::<u8>(), 0..2048)) {
        let root = common::unique_dir("garbage-toml");
        let path = root.join("conf.toml");
        std::fs::write(&path, &bytes).unwrap();
        let _ = load_from(&path, &root, &root.join("state"), &root.join("home"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Mutations (truncate / byte-flip) of a valid conf.toml:
    /// load_from never panics; rotate either fails leaving the file
    /// byte-identical, or succeeds. If the mutated config still
    /// loads, the new token is present; invalid mutated fields may
    /// make load_from return Err.
    #[test]
    fn toml_mutations_never_panic_and_rotate_is_atomic(
        cut in 0usize..200,
        flip_at in 0usize..200,
        flip in any::<u8>(),
    ) {
        let root = common::unique_dir("garbage-toml-mut");
        let path = root.join("conf.toml");
        let valid = "token = \"0123456789abcdef0123456789abcdef\"\nhost = \"127.0.0.1\"\nport = 18765\n";
        let mut bytes = valid.as_bytes().to_vec();
        if cut < bytes.len() {
            bytes.truncate(cut);
        }
        if flip_at < bytes.len() {
            bytes[flip_at] = flip;
        }
        std::fs::write(&path, &bytes).unwrap();
        let _ = load_from(&path, &root, &root.join("state"), &root.join("home"));
        let new_token = "fedcba9876543210fedcba9876543210";
        match rotate_token_in_file(&path, new_token) {
            Ok(()) => {
                if let Ok(cfg) = load_from(&path, &root, &root.join("state"), &root.join("home")) {
                    prop_assert_eq!(cfg.token, new_token);
                }
            }
            Err(_) => {
                prop_assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Deterministic mutations of valid requests: truncation at many
/// lengths, type swaps, deep nesting, invalid UTF-8, BOM, empty,
/// whitespace, a 1 MiB string, duplicate keys, trailing garbage.
#[tokio::test]
async fn handle_raw_mutations() {
    let (state, root) = common::make_state("garbage-mut");
    let valid = br#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#.to_vec();
    let mut cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        b" ".to_vec(),
        b"\xef\xbb\xbf{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}".to_vec(), // BOM
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"} trailing".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"id\":2,\"method\":\"ping\"}".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":42}".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":null}".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"id\":{},\"method\":\"ping\"}".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"id\":[1],\"method\":\"ping\",\"params\":[1,2]}".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"id\":1}".to_vec(),
        b"[]".to_vec(),
        b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]".to_vec(),
        b"null".to_vec(),
        b"42".to_vec(),
        b"\"ping\"".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":null}".to_vec(),
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":42,\"arguments\":[]}}".to_vec(),
        vec![0xff, 0xfe, 0x7b, 0x22], // invalid UTF-8
        format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{{\"x\":\"{}\"}}}}",
            "a".repeat(1024 * 1024)
        )
        .into_bytes(),
    ];
    // Deep nesting (past serde_json's recursion limit): parse error,
    // not a stack overflow.
    let deep = format!("{}1{}", "[".repeat(500), "]".repeat(500));
    cases.push(deep.into_bytes());
    let deep_obj = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{}}}",
        "{\"a\":".repeat(300) + "1" + &"}".repeat(300)
    );
    cases.push(deep_obj.into_bytes());
    // Truncations of a valid request at every length.
    for n in 0..valid.len() {
        cases.push(valid[..n].to_vec());
    }
    for case in &cases {
        let (status, body) = handle_raw(case, &state).await;
        assert_envelope(status, &body);
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// One tools/call through dispatch; returns the response body.
async fn call(state: &AppState, name: &str, args: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": args},
    });
    let resp = dispatch(&body, state).await;
    assert_eq!(resp.status, 200, "{name} {args}");
    let body = resp.body.expect("tools/call always has a body");
    assert_eq!(body["jsonrpc"], "2.0");
    body
}

/// True when the call was refused: a JSON-RPC error, an isError
/// result, or a result dict carrying an `error` key.
fn refused(body: &Value) -> bool {
    if body.get("error").is_some() {
        return true;
    }
    let result = &body["result"];
    result["isError"] == json!(true) || result["structuredContent"].get("error").is_some()
}

/// Garbage arguments for every one of the 24 tools. Mutating tools
/// get only invalid arguments; read tools get nonexistent scratch
/// paths (plus the safe valid executions noted inline). Afterwards
/// the scratch tree must contain nothing the calls created.
#[tokio::test]
async fn dispatch_garbage_args_all_tools() {
    let (state, root) = common::make_state("garbage-tools");
    let scratch = root.join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let missing = scratch.join("does-not-exist.txt");
    let missing_s = missing.to_string_lossy().into_owned();
    let state_s = root.join("state").to_string_lossy().into_owned();

    // (tool, args) — every entry must be refused.
    let refused_cases: Vec<(&str, Value)> = vec![
        // Shell: wrong type, missing, unknown arg, metacharacters
        // (allowlist mode rejects before any exec).
        ("shell_exec", json!({})),
        ("shell_exec", json!({"command": 42})),
        ("shell_exec", json!({"command": "echo hi; echo bye"})),
        ("shell_exec", json!({"command": "echo hi", "bogus": 1})),
        ("start_process", json!({})),
        ("start_process", json!({"command": ["sleep", "1"]})),
        ("start_process", json!({"command": "sleep 1 | cat"})),
        // Files: nonexistent / protected / wrong types.
        ("read_file", json!({})),
        ("read_file", json!({"path": missing_s})),
        ("read_file", json!({"path": 42})),
        ("write_file", json!({"path": missing_s})),
        (
            "write_file",
            json!({"path": format!("{state_s}/evil.txt"), "content": "x"}),
        ),
        ("list_directory", json!({"path": missing_s})),
        ("list_directory", json!({"path": missing_s, "offset": -1})),
        ("search_files", json!({"path": missing_s, "pattern": "x"})),
        (
            "search_files",
            json!({"path": scratch.to_string_lossy(), "pattern": 42}),
        ),
        (
            "edit_file",
            json!({"path": missing_s, "old_text": "a", "new_text": "b"}),
        ),
        ("file_stat", json!({"path": missing_s})),
        (
            "copy_file",
            json!({"src": missing_s, "dst": scratch.join("copy.txt").to_string_lossy()}),
        ),
        (
            "move_file",
            json!({"src": missing_s, "dst": scratch.join("moved.txt").to_string_lossy()}),
        ),
        ("delete_file", json!({"path": missing_s})),
        ("delete_file", json!({"path": state_s, "recursive": true})),
        // Processes: unknown/untracked PIDs are refused, never signalled.
        ("get_process_output", json!({"pid": 999_999_999})),
        ("get_process_output", json!({"pid": "1"})),
        ("kill_process", json!({"pid": 999_999_999})),
        ("kill_process", json!({"pid": -1})),
        ("kill_process", json!({})),
        // Download: rejected scheme / credentials, before any I/O.
        (
            "download_file",
            json!({"url": "file:///etc/passwd", "destination": scratch.join("dl").to_string_lossy()}),
        ),
        (
            "download_file",
            json!({"url": "https://user:pass@example.com/x", "destination": scratch.join("dl").to_string_lossy()}),
        ),
        ("download_file", json!({"url": 42, "destination": "x"})),
        // UI: out-of-range values are rejected before any display.
        ("take_screenshot", json!({"delay": 999.0})),
        ("take_screenshot", json!({"delay": -1.0})),
        ("click", json!({"x": -1, "y": 0})),
        ("click", json!({"x": 0, "y": 0, "clicks": 0})),
        ("move_mouse", json!({"x": -5, "y": -5})),
        ("move_mouse", json!({"x": 0, "y": 0, "duration": 999.0})),
        ("type_text", json!({"text": "x".repeat(200 * 1024)})),
        ("type_text", json!({"text": 42})),
        ("press_key", json!({"key": "definitely-not-a-key"})),
        ("press_key", json!({"key": ""})),
        ("scroll", json!({"amount": 999_999})),
        ("scroll", json!({"amount": "up"})),
        // Read-class with garbage pagination.
        ("list_processes", json!({"offset": -1})),
        ("list_processes", json!({"limit": 0})),
        ("disk_usage", json!({"path": 42})),
        ("system_info", json!({"bogus": 1})),
        ("get_agent_skills", json!({"bogus": 1})),
    ];
    let mut covered: Vec<&str> = Vec::new();
    for (name, args) in &refused_cases {
        let body = call(&state, name, args.clone()).await;
        assert!(refused(&body), "{name} {args} was not refused: {body}");
        if !covered.contains(name) {
            covered.push(name);
        }
    }
    assert_eq!(
        covered.len(),
        pcms::TOOL_NAMES.len(),
        "garbage table must cover all 24 tools, covered: {covered:?}"
    );
    for name in pcms::TOOL_NAMES {
        assert!(covered.contains(name), "tool {name} not covered");
    }

    // Safe valid executions (read-class, scratch only).
    for (name, args) in [
        ("system_info", json!({})),
        ("get_agent_skills", json!({})),
        ("list_processes", json!({"limit": 5})),
        ("disk_usage", json!({"path": scratch.to_string_lossy()})),
        ("list_directory", json!({"path": scratch.to_string_lossy()})),
        ("file_stat", json!({"path": scratch.to_string_lossy()})),
    ] {
        let body = call(&state, name, args).await;
        assert!(!refused(&body), "{name} should succeed: {body}");
    }

    // No side effects in scratch: still empty.
    let leftovers: Vec<PathBuf> = std::fs::read_dir(&scratch)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert!(leftovers.is_empty(), "garbage calls created {leftovers:?}");
    let _ = std::fs::remove_dir_all(&root);
}
