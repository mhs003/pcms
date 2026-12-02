//! Audit log: one JSON object per line at `<state_dir>/audit.log`
//! (size-rotated like the server log), recording every `tools/call`:
//! `{ts, tool, args, decision, ok, duration_ms}`.
//!
//! Arguments are redacted and truncated before they reach disk:
//! strings pass through the [`Redactor`] (current + retired tokens,
//! home/state paths, control characters escaped) and are capped at
//! 100 characters; `content` / `text` values (file contents, typed
//! text) are never logged at all, only their length.
//!
//! Fail mode: when `[safety.audit] enabled` (the default), a
//! mutating tool's intent entry (`decision: "allow"`, `ok: null`)
//! is appended BEFORE dispatch; if that append fails the tool does
//! not execute (fail closed). A completion entry (`ok`, real
//! `duration_ms`) follows. Read-only tools get a single completion
//! entry and fail open (a broken audit log must not block reads).
//! Denied attempts (hidden/unknown tool, invalid params) get a
//! single `decision: "deny"` entry.

use crate::logging::SizeRotatingWriter;
use crate::redact::Redactor;
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

/// Maximum length of a logged argument string, in characters.
const MAX_ARG_CHARS: usize = 100;

#[derive(Debug)]
pub struct AuditLog {
    enabled: bool,
    writer: Mutex<Option<SizeRotatingWriter>>,
    open_error: Option<String>,
}

impl AuditLog {
    /// Open (creating if needed) the audit log at `path` when
    /// enabled. An open failure is remembered, not fatal at startup:
    /// mutating tools then fail closed at call time, reads proceed.
    pub fn new(path: &Path, enabled: bool) -> Self {
        if !enabled {
            return Self {
                enabled,
                writer: Mutex::new(None),
                open_error: None,
            };
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match SizeRotatingWriter::new(path.to_path_buf()) {
            Ok(w) => Self {
                enabled,
                writer: Mutex::new(Some(w)),
                open_error: None,
            },
            Err(e) => Self {
                enabled,
                writer: Mutex::new(None),
                open_error: Some(e.to_string()),
            },
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Append one entry. `Ok` when disabled. `Err` when enabled but
    /// the entry could not be written.
    pub fn append(
        &self,
        tool: &str,
        args: &Value,
        decision: &str,
        ok: Option<bool>,
        duration_ms: u64,
        redactor: &Redactor,
    ) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if let Some(err) = &self.open_error {
            return Err(format!("audit log unavailable: {err}"));
        }
        let entry = serde_json::json!({
            "ts": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3f+00:00").to_string(),
            "tool": tool,
            "args": redact_args(args, redactor),
            "decision": decision,
            "ok": ok,
            "duration_ms": duration_ms,
        });
        let mut line = serde_json::to_string(&entry).map_err(|e| e.to_string())?;
        line.push('\n');
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(w) => w
                .write_all(line.as_bytes())
                .and_then(|()| w.flush())
                .map_err(|e| format!("audit log write failed: {e}")),
            None => Err("audit log unavailable".to_string()),
        }
    }
}

/// Redact/truncate tool arguments for the audit log (recursive,
/// depth-capped). `content`/`text`/`old_text`/`new_text` values are omitted entirely.
pub fn redact_args(args: &Value, redactor: &Redactor) -> Value {
    fn walk(value: &Value, key: Option<&str>, depth: usize, redactor: &Redactor) -> Value {
        if matches!(
            key,
            Some("content") | Some("text") | Some("old_text") | Some("new_text")
        ) {
            if let Some(s) = value.as_str() {
                return Value::String(format!("<omitted {} chars>", s.chars().count()));
            }
        }
        match value {
            Value::String(s) => {
                let clean = redactor.sanitize_log(s);
                if clean.chars().count() > MAX_ARG_CHARS {
                    Value::String(format!(
                        "{}...",
                        clean.chars().take(MAX_ARG_CHARS).collect::<String>()
                    ))
                } else {
                    Value::String(clean)
                }
            }
            Value::Array(items) if depth < 4 => Value::Array(
                items
                    .iter()
                    .map(|v| walk(v, None, depth + 1, redactor))
                    .collect(),
            ),
            Value::Object(map) if depth < 4 => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), walk(v, Some(k), depth + 1, redactor)))
                    .collect(),
            ),
            Value::Array(_) | Value::Object(_) => Value::String("<omitted>".to_string()),
            other => other.clone(),
        }
    }
    walk(args, None, 0, redactor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor() -> Redactor {
        Redactor::new("/home/test", "/srv", "sekrit-token-123")
    }

    #[test]
    fn redact_args_omits_content_and_redacts_token() {
        let args = serde_json::json!({
            "path": "/home/test/file.txt",
            "content": "file body sekrit-token-123",
            "text": "typed sekrit-token-123",
            "command": "echo sekrit-token-123\nFAKE",
            "timeout": 5,
        });
        let out = redact_args(&args, &redactor());
        let text = out.to_string();
        assert!(!text.contains("sekrit-token-123"), "{text}");
        assert!(!text.contains("file body"), "{text}");
        assert_eq!(out["content"], "<omitted 26 chars>");
        assert_eq!(out["path"], "~/file.txt");
        assert_eq!(out["command"], "echo <token>\\nFAKE");
        assert_eq!(out["timeout"], 5);
    }

    #[test]
    fn append_writes_jsonl_and_disabled_is_noop() {
        let dir = std::env::temp_dir().join("pcms-audit-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("audit.log");
        let log = AuditLog::new(&path, true);
        log.append(
            "shell_exec",
            &serde_json::json!({"command": "echo sekrit-token-123"}),
            "allow",
            Some(true),
            12,
            &redactor(),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sekrit-token-123"));
        let entry: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(entry["tool"], "shell_exec");
        assert_eq!(entry["decision"], "allow");
        assert_eq!(entry["ok"], true);
        assert_eq!(entry["duration_ms"], 12);
        // Disabled: no file touched, always Ok.
        let off_path = dir.join("off.log");
        let off = AuditLog::new(&off_path, false);
        off.append(
            "x",
            &serde_json::json!({}),
            "deny",
            Some(false),
            0,
            &redactor(),
        )
        .unwrap();
        assert!(!off_path.exists());
        // Unopenable path: append fails (mutating tools fail closed).
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "file, not a dir").unwrap();
        let bad = AuditLog::new(&blocker.join("audit.log"), true);
        assert!(bad
            .append("x", &serde_json::json!({}), "allow", None, 0, &redactor())
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
