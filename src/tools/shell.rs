//! `shell_exec` (spec §5.1).
//!
//! Runs via `sh -c` on Linux (`cmd.exe /C` on Windows), waits, returns
//! stdout/stderr/exit code. Timeout is clamped to `[1, MAX_SHELL_TIMEOUT]`.
//! On timeout the **whole process tree** is killed (descendants first,
//! SIGKILL) and partial output is **discarded** (`stdout ""`, `stderr
//! "Timed out"`, `exit_code -1`, `timed_out true`).
//!
//! The `Popen`-outside-`try` edge (spec §5.1, §13 item 25): a spawn failure
//! — e.g. a nonexistent `working_dir` — is returned as `Err(ToolError)`,
//! which the MCP layer renders as an `isError` result, NOT as a
//! `{"error": ...}` dict. That is the Python distinction (the exception
//! propagates out of the tool) as far as this transport can express it.
//!
//! All blocking work (spawn, pipe draining, waiting) runs on
//! `spawn_blocking`, so a slow command never stalls `/health`.
//!
//! DECISION (spec §13 item 25 / §5.1): Python decodes stdout/stderr with
//! `text=True` (strict locale decoding — undecodable bytes would raise
//! inside `communicate()` and land on the exception path). This port
//! decodes lossy instead: undecodable bytes become U+FFFD rather than
//! failing the whole call. The difference is unobservable for the
//! overwhelmingly common case (valid UTF-8 output) and avoids losing a
//! command's output over one stray byte.

use crate::redact::Redactor;
use crate::server::AppState;
use crate::tools::{ok_dict, ToolError, ToolResult};
use serde_json::Value;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default per-stream output cap for `shell_exec` (and the screenshot
/// capture chain, which passes this directly): 1 MiB. Configurable via
/// `max_shell_output_bytes` in conf.toml.
pub(crate) const DEFAULT_MAX_SHELL_OUTPUT_BYTES: u64 = 1024 * 1024;

/// Drain `reader` to EOF in 64 KiB chunks, keeping only the first `cap`
/// bytes. Draining continues (discarding) past the cap so the child
/// never blocks on a full pipe; a truncated stream gets a marker line
/// appended naming the cap.
fn drain_capped<R: Read>(mut reader: R, cap: usize) -> Vec<u8> {
    let mut kept: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(kept.len());
                if n > room {
                    truncated = true;
                }
                kept.extend_from_slice(&chunk[..n.min(room)]);
            }
            Err(_) => break,
        }
    }
    if truncated {
        kept.extend_from_slice(
            format!("\n[output truncated: showing first {cap} bytes]").as_bytes(),
        );
    }
    kept
}

/// Collect a reader thread's result with a bounded wait: a grandchild
/// that inherited the pipe and outlives the child must not hang the
/// call forever (the old `join()` did exactly that).
fn recv_reader(rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>) -> Vec<u8> {
    rx.and_then(|rx| rx.recv_timeout(Duration::from_secs(2)).ok())
        .unwrap_or_default()
}

/// Result of a blocking shell run: either a spawn failure (before any
/// process existed — the `Popen`-outside-`try` case) or the outcome dict.
pub(crate) enum ShellRun {
    SpawnFailed(String),
    Done(Value),
}

/// Run a shell command synchronously on a blocking thread, with a timeout
/// in seconds. Shared by `shell_exec` and the screenshot capture chain
/// (which only needs the exit code).
///
/// `working_dir` of `None` means the server's cwd. On timeout the whole
/// tree is SIGKILLed and the run reports `timed_out` with output discarded.
pub(crate) fn run_shell_blocking(
    command: &str,
    timeout: Duration,
    working_dir: Option<&str>,
    max_output_bytes: u64,
    redactor: &Redactor,
) -> ShellRun {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd.exe");
        c.arg("/C").arg(command);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child: Child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            // Spawn failure (e.g. bad working_dir): Python's Popen raises
            // FileNotFoundError here. Reproduce that class/message.
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                match working_dir {
                    Some(dir) => redactor.safe_error(
                        "FileNotFoundError",
                        &format!("[Errno 2] No such file or directory: '{dir}'"),
                    ),
                    None => redactor.safe_error("FileNotFoundError", &e.to_string()),
                }
            } else {
                crate::tools::io_error_string(redactor, &e, working_dir)
            };
            return ShellRun::SpawnFailed(msg);
        }
    };
    let pid = child.id();
    let cap = usize::try_from(max_output_bytes).unwrap_or(usize::MAX);
    let out_reader = child.stdout.take().map(|out| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(drain_capped(out, cap));
        });
        rx
    });
    let err_reader = child.stderr.take().map(|err| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(drain_capped(err, cap));
        });
        rx
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                // `communicate()`-style failure (not a timeout): kill the
                // tree and report the sanitised error, exit_code -1.
                crate::tools::process::kill_tree_sigkill(pid);
                let _ = child.wait();
                let _ = recv_reader(out_reader);
                let _ = recv_reader(err_reader);
                return ShellRun::Done(serde_json::json!({
                    "stdout": "",
                    "stderr": redactor.safe_error("OSError", &e.to_string()),
                    "exit_code": -1,
                    "timed_out": false,
                }));
            }
        }
    };

    let Some(status) = status else {
        // Timeout: kill the whole tree, wait up to 2 s, discard output.
        crate::tools::process::kill_tree_sigkill(pid);
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait().map(|s| s.is_none()).unwrap_or(false) {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // Collect the readers with a bounded wait, never a join: a
        // surviving grandchild holding a pipe open would block a join
        // forever. The tree kill closes the pipes in the normal case;
        // the partial output is discarded either way.
        let _ = recv_reader(out_reader);
        let _ = recv_reader(err_reader);
        return ShellRun::Done(serde_json::json!({
            "stdout": "",
            "stderr": "Timed out",
            "exit_code": -1,
            "timed_out": true,
        }));
    };

    let stdout = recv_reader(out_reader);
    let stderr = recv_reader(err_reader);
    // Python returncode is -N when killed by signal N.
    let exit_code = exit_code_of(&status);
    ShellRun::Done(serde_json::json!({
        "stdout": String::from_utf8_lossy(&stdout),
        "stderr": String::from_utf8_lossy(&stderr),
        "exit_code": exit_code,
        "timed_out": false,
    }))
}

/// Exit code in Python `returncode` terms: the code, or `-signal` when the
/// process died from a signal.
#[cfg(unix)]
pub(crate) fn exit_code_of(status: &std::process::ExitStatus) -> i64 {
    use std::os::unix::process::ExitStatusExt;
    match status.code() {
        Some(c) => c as i64,
        None => -(status.signal().unwrap_or(0) as i64),
    }
}

#[cfg(not(unix))]
pub(crate) fn exit_code_of(status: &std::process::ExitStatus) -> i64 {
    status.code().unwrap_or(-1) as i64
}

pub async fn run(args: &Value, state: &AppState) -> ToolResult {
    let command = crate::tools::arg_str(args, "command", "").to_string();
    let timeout_arg = crate::tools::arg_i64(args, "timeout", 30);
    let working_dir = crate::tools::arg_opt_str(args, "working_dir").map(|s| s.to_string());
    // Clamp: min(max(1, timeout), MAX_SHELL_TIMEOUT).
    let capped = (timeout_arg.max(1) as u64).min(state.config.max_shell_timeout);
    let audit = if command.chars().count() <= 200 {
        command.clone()
    } else {
        format!("{}...", command.chars().take(200).collect::<String>())
    };
    // Log line mirrors Python: shell_exec timeout=<capped> cwd=<working_dir> cmd='<cmd>'.
    // The command text is logged raw (spec §8.1), truncated to 200 chars.
    tracing::info!(
        "shell_exec timeout={capped} cwd={} cmd='{audit}'",
        working_dir.as_deref().unwrap_or("None")
    );
    let redactor: Arc<Redactor> = state.redactor.clone();
    let max_output_bytes = state.config.max_shell_output_bytes;
    let outcome = tokio::task::spawn_blocking(move || {
        run_shell_blocking(
            &command,
            Duration::from_secs(capped),
            working_dir.as_deref(),
            max_output_bytes,
            &redactor,
        )
    })
    .await
    .map_err(|e| ToolError(format!("shell_exec failed: {e}")))?;
    match outcome {
        ShellRun::SpawnFailed(msg) => Err(ToolError(msg)),
        ShellRun::Done(dict) => ok_dict(dict),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_capped_keeps_small_output_unchanged() {
        assert_eq!(
            drain_capped(std::io::Cursor::new(b"hello".to_vec()), 1024),
            b"hello".to_vec()
        );
        // Exactly at the cap: no marker.
        assert_eq!(
            drain_capped(std::io::Cursor::new(vec![b'x'; 100]), 100),
            vec![b'x'; 100]
        );
    }

    #[test]
    fn drain_capped_truncates_and_marks() {
        let out = drain_capped(std::io::Cursor::new(vec![b'x'; 200_000]), 65_536);
        let marker = b"\n[output truncated: showing first 65536 bytes]";
        assert_eq!(out.len(), 65_536 + marker.len());
        assert!(out[..65_536].iter().all(|b| *b == b'x'));
        assert_eq!(&out[65_536..], marker);
    }
}
