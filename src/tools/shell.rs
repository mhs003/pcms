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
    let mut out_reader = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf);
            buf
        })
    });
    let mut err_reader = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err.read_to_end(&mut buf);
            buf
        })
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
                let _ = out_reader.take().map(|h| h.join());
                let _ = err_reader.take().map(|h| h.join());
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
        // Do NOT join the reader threads here: a surviving grandchild
        // holding a pipe open would block the join forever. The tree kill
        // closes the pipes in the normal case; a leaked reader thread is
        // detached and harmless, and the partial output is discarded anyway.
        return ShellRun::Done(serde_json::json!({
            "stdout": "",
            "stderr": "Timed out",
            "exit_code": -1,
            "timed_out": true,
        }));
    };

    let stdout = out_reader
        .take()
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = err_reader
        .take()
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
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
    let outcome = tokio::task::spawn_blocking(move || {
        run_shell_blocking(
            &command,
            Duration::from_secs(capped),
            working_dir.as_deref(),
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
