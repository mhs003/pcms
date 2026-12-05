//! `shell_exec` (spec §5.1), gated by `[safety.shell]`.
//!
//! Default allowlist mode: no shell at all — the command is tokenized,
//! shell metacharacters outside quotes are rejected, argv[0]'s basename
//! must be in `allowed_commands`, and argv is exec'd directly.
//! `denied_commands` refuses named commands in every mode, including
//! `unrestricted` (deny wins over allowlist and unrestricted).
//! `unrestricted` mode runs via `sh -c` on Linux (`cmd.exe /C` on
//! Windows); `deny` mode always fails. Internal commands (screenshot
//! capture) bypass the user gate via the direct-exec helper. Waits and
//! returns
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

use crate::config::{ShellMode, ShellSafetyConfig};
use crate::redact::Redactor;
use crate::server::AppState;
use crate::tools::{err_dict, ok_dict, ToolError, ToolResult};
use serde_json::Value;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What a user command was gated into: a raw shell string
/// (`unrestricted` mode only) or a direct argv exec (`allowlist` mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GatedCommand {
    Shell(String),
    Argv(Vec<String>),
}

/// Apply `[safety.shell]` to a user-supplied command (`shell_exec` /
/// `start_process` — both share this gate). Internal commands never
/// pass through here.
pub(crate) fn gate_command(command: &str, cfg: &ShellSafetyConfig) -> Result<GatedCommand, String> {
    if let Some(gated) = gate_mode_shortcut(command, cfg, cfg!(windows)) {
        return gated;
    }
    check_allowed_argv(tokenize(command)?, cfg, cfg!(windows))
}

/// [`gate_command`] with the platform passed in, so Windows path
/// handling is unit-testable on any OS. `windows_paths` selects
/// Windows tokenizing/basename rules (backslash is a path separator,
/// `.exe` is stripped, names match case-insensitively).
#[cfg(test)]
fn gate_command_with(
    command: &str,
    cfg: &ShellSafetyConfig,
    windows_paths: bool,
) -> Result<GatedCommand, String> {
    if let Some(gated) = gate_mode_shortcut(command, cfg, windows_paths) {
        return gated;
    }
    check_allowed_argv(tokenize_with(command, windows_paths)?, cfg, windows_paths)
}

/// The `deny`/`unrestricted` outcomes, shared by both gate entry
/// points; `None` means allowlist mode still has to tokenize/check.
fn gate_mode_shortcut(
    command: &str,
    cfg: &ShellSafetyConfig,
    windows_paths: bool,
) -> Option<Result<GatedCommand, String>> {
    match cfg.mode {
        ShellMode::Deny => Some(Err(
            "shell execution is disabled by [safety.shell] mode = \"deny\"".to_string(),
        )),
        ShellMode::Unrestricted => {
            if let Some(denied) = first_denied_in_shell_string(command, cfg, windows_paths) {
                return Some(Err(format!(
                    "command '{denied}' is denied by [safety.shell] denied_commands"
                )));
            }
            Some(Ok(GatedCommand::Shell(command.to_string())))
        }
        ShellMode::Allowlist => None,
    }
}

/// True iff `name` (a command token) is denied by `denied_commands`,
/// matched by basename, so `/usr/bin/rm` matches `rm` (and
/// `C:\\Windows\\System32\\rm.exe` matches `rm` in Windows mode).
fn is_denied_command(name: &str, cfg: &ShellSafetyConfig, windows_paths: bool) -> bool {
    let base = command_basename_with(name, windows_paths);
    cfg.denied_commands.iter().any(|entry| {
        command_names_equal(
            &command_basename_with(entry, windows_paths),
            &base,
            windows_paths,
        )
    })
}

/// First denied command in a raw shell string, if any. Splits on shell
/// operators (`;`, `&&`, `||`, `|`, `&`) outside quotes and checks the
/// first token of each segment, skipping a leading `sudo`/`doas`.
/// Arguments are never checked, so `echo rm` is allowed. This is a
/// guard rail, not a sandbox: a denied command can still be reached
/// indirectly (e.g. `sh -c rm`, `python -c`, a script that calls it).
fn first_denied_in_shell_string(
    command: &str,
    cfg: &ShellSafetyConfig,
    windows_paths: bool,
) -> Option<String> {
    let mut segments: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = command.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ';' | '&' | '|' if !in_single && !in_double => {
                segments.push(&command[start..i]);
                // Skip the second char of && / ||.
                if (c == '&' || c == '|') && chars.peek().map(|(_, n)| *n) == Some(c) {
                    chars.next();
                }
                start = i + 1;
                // Skip a second operator char already consumed above
                // by moving start past it.
                if (c == '&' || c == '|') && command[start..].starts_with(c) {
                    start += 1;
                }
            }
            _ => {}
        }
    }
    segments.push(&command[start..]);
    for segment in segments {
        let mut tokens = segment.split_whitespace();
        let Some(mut first) = tokens.next() else {
            continue;
        };
        // Skip a privilege-escalation prefix: `sudo rm` is still rm.
        if first == "sudo" || first == "doas" {
            let Some(next) = tokens.next() else {
                continue;
            };
            first = next;
        }
        let first = first.trim_matches(|c| c == '\'' || c == '"');
        if is_denied_command(first, cfg, windows_paths) {
            return Some(command_basename_with(first, windows_paths));
        }
    }
    None
}

/// Allowlist check on already-tokenized argv: argv[0]'s basename
/// must be in `allowed_commands`.
fn check_allowed_argv(
    argv: Vec<String>,
    cfg: &ShellSafetyConfig,
    windows_paths: bool,
) -> Result<GatedCommand, String> {
    let Some(argv0) = argv.first() else {
        return Err("empty command".to_string());
    };
    let base = command_basename_with(argv0, windows_paths);
    if is_denied_command(argv0, cfg, windows_paths) {
        return Err(format!(
            "command '{base}' is denied by [safety.shell] denied_commands"
        ));
    }
    let allowed = cfg.allowed_commands.iter().any(|entry| {
        command_names_equal(
            &command_basename_with(entry, windows_paths),
            &base,
            windows_paths,
        )
    });
    if !allowed {
        return Err(format!(
            "command '{base}' is not in [safety.shell] allowed_commands"
        ));
    }
    Ok(GatedCommand::Argv(argv))
}

/// Basename of a command path (`/bin/echo` → `echo`,
/// `C:\Windows\System32\ping.exe` → `ping` in Windows mode,
/// where a trailing `.exe` is stripped for matching).
fn command_basename_with(command: &str, windows_paths: bool) -> String {
    let base = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .to_string();
    if windows_paths && base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        return base[..base.len() - 4].to_string();
    }
    base
}

fn command_names_equal(a: &str, b: &str, windows_paths: bool) -> bool {
    if windows_paths {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Tokenize a command line for allowlist mode on this platform.
/// See [`tokenize_with`].
pub(crate) fn tokenize(command: &str) -> Result<Vec<String>, String> {
    tokenize_with(command, cfg!(windows))
}

/// Tokenize a command line for allowlist mode. Single/double quotes
/// are honoured; shell metacharacters outside quotes
/// (`; & | > < \` $ ( ) { } [ ] * ? ~ #` and newlines/control chars)
/// are rejected — when in doubt, reject. The result is exec'd directly
/// as argv, never through a shell, so quoted metacharacters are inert.
///
/// Backslash handling is platform-specific. On Unix it is an escape
/// character (inside double quotes it escapes only `"`, `\`, `$`,
/// and `` ` ``). In Windows mode (`windows_paths`) a backslash is a
/// literal path separator — `C:\Windows\System32\ping.exe`
/// tokenizes intact — except inside double quotes, where it escapes
/// only `"` and `\` (so a quoted path ending in a backslash is
/// written `"C:\dir\"`). Single quotes keep their Unix meaning
/// in both modes: everything literal until the closing quote.
fn tokenize_with(command: &str, windows_paths: bool) -> Result<Vec<String>, String> {
    let mut argv: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => {
                if started {
                    argv.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) => current.push(ch),
                        None => return Err("unterminated single quote in command".to_string()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            // Windows mode: only " and \ are escapes;
                            // any other backslash is a path separator
                            // and is kept verbatim (fallthrough below).
                            Some(escaped @ ('"' | '\\')) => current.push(escaped),
                            Some(escaped @ ('$' | '`')) if !windows_paths => current.push(escaped),
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                            }
                            None => return Err("unterminated double quote in command".to_string()),
                        },
                        Some(ch) => current.push(ch),
                        None => return Err("unterminated double quote in command".to_string()),
                    }
                }
            }
            '\\' if windows_paths => {
                // Windows path separator, never an escape: keep it
                // (a trailing one is a directory path, not an error).
                started = true;
                current.push('\\');
            }
            '\\' => {
                started = true;
                match chars.next() {
                    Some(escaped) => current.push(escaped),
                    None => return Err("trailing backslash in command".to_string()),
                }
            }
            ';' | '&' | '|' | '>' | '<' | '`' | '$' | '(' | ')' | '{' | '}' | '[' | ']' | '*'
            | '?' | '~' | '#' => {
                return Err(format!(
                    "shell metacharacter '{c}' is not allowed in allowlist mode; \
                     set [safety.shell] mode = \"unrestricted\" for full shell syntax"
                ));
            }
            c if c.is_control() => {
                return Err("control character in command is not allowed".to_string());
            }
            c => {
                started = true;
                current.push(c);
            }
        }
    }
    if started {
        argv.push(current);
    }
    Ok(argv)
}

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
    let (cmd, program) = {
        let mut c = Command::new("cmd.exe");
        c.arg("/C").arg(command);
        (c, "cmd.exe")
    };
    #[cfg(not(windows))]
    let (cmd, program) = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        (c, "sh")
    };
    run_command_blocking(
        cmd,
        program,
        timeout,
        working_dir,
        max_output_bytes,
        redactor,
    )
}

/// Direct argv exec (no shell), same timeout/output-cap/tree-kill
/// machinery. Used by allowlist mode and by internal commands
/// (screenshot capture), which bypass the user gate.
pub(crate) fn run_argv_blocking(
    argv: &[String],
    timeout: Duration,
    working_dir: Option<&str>,
    max_output_bytes: u64,
    redactor: &Redactor,
) -> ShellRun {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    run_command_blocking(
        cmd,
        &argv[0],
        timeout,
        working_dir,
        max_output_bytes,
        redactor,
    )
}

/// Which path a spawn `NotFound` should blame. The OS reports the same
/// error for a missing program and a missing `current_dir` (on Windows
/// both are `ERROR_FILE_NOT_FOUND`), so the working directory is only
/// blamed when it actually is not an existing directory; otherwise the
/// program is. `None` means neither is known — fall back to the OS
/// error text.
fn spawn_not_found_blame<'a>(
    program: Option<&'a str>,
    working_dir: Option<&'a str>,
    working_dir_is_dir: bool,
) -> Option<&'a str> {
    if let Some(dir) = working_dir {
        if !working_dir_is_dir {
            return Some(dir);
        }
    }
    program
}

/// `FileNotFoundError` message for a spawn failure, naming the program
/// or the working directory, whichever is actually missing.
pub(crate) fn spawn_not_found_message(
    redactor: &Redactor,
    program: Option<&str>,
    working_dir: Option<&str>,
    err: &std::io::Error,
) -> String {
    let working_dir_is_dir = working_dir
        .map(|dir| std::path::Path::new(dir).is_dir())
        .unwrap_or(false);
    match spawn_not_found_blame(program, working_dir, working_dir_is_dir) {
        Some(path) => redactor.safe_error(
            "FileNotFoundError",
            &format!("[Errno 2] No such file or directory: '{path}'"),
        ),
        None => redactor.safe_error("FileNotFoundError", &err.to_string()),
    }
}

fn run_command_blocking(
    mut cmd: Command,
    program: &str,
    timeout: Duration,
    working_dir: Option<&str>,
    max_output_bytes: u64,
    redactor: &Redactor,
) -> ShellRun {
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child: Child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            // Spawn failure (e.g. bad working_dir): Python's Popen raises
            // FileNotFoundError here. Reproduce that class/message,
            // blaming the program or the working directory, whichever
            // is actually missing.
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                spawn_not_found_message(redactor, Some(program), working_dir, &e)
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
    // The command text is truncated to 200 chars, then log-sanitised:
    // control characters are escaped (no forged log lines) and tokens
    // are redacted.
    tracing::info!(
        "shell_exec timeout={capped} cwd={} cmd='{}'",
        state
            .redactor
            .sanitize_log(working_dir.as_deref().unwrap_or("None")),
        state.redactor.sanitize_log(&audit)
    );
    // Explicit working_dir is path-checked (argv paths are not; see
    // crate::safety module docs for the honest limitation).
    if let Some(dir) = &working_dir {
        if let Err(msg) = crate::safety::check_path(
            state,
            std::path::Path::new(dir),
            crate::safety::PathAccess::Write,
        ) {
            return err_dict(state.redactor.sanitize(&msg));
        }
    }
    let gated = match gate_command(&command, &state.config.safety.shell) {
        Ok(g) => g,
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };
    let redactor: Arc<Redactor> = state.redactor.clone();
    let max_output_bytes = state.config.max_shell_output_bytes;
    let outcome = tokio::task::spawn_blocking(move || match &gated {
        GatedCommand::Shell(command) => run_shell_blocking(
            command,
            Duration::from_secs(capped),
            working_dir.as_deref(),
            max_output_bytes,
            &redactor,
        ),
        GatedCommand::Argv(argv) => run_argv_blocking(
            argv,
            Duration::from_secs(capped),
            working_dir.as_deref(),
            max_output_bytes,
            &redactor,
        ),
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

    fn allowlist_cfg() -> ShellSafetyConfig {
        // Explicit list, not the platform default: the Windows
        // default set has no `echo` (not a Windows executable).
        ShellSafetyConfig {
            mode: ShellMode::Allowlist,
            allowed_commands: vec!["echo".to_string()],
            denied_commands: vec![],
        }
    }

    #[test]
    fn tokenize_quotes_and_escapes() {
        // Unix mode (windows_paths = false): backslash is an escape.
        let unix = |cmd: &str| tokenize_with(cmd, false);
        assert_eq!(
            unix("echo hello world").unwrap(),
            vec!["echo", "hello", "world"]
        );
        assert_eq!(
            unix("grep -r 'a;b|c' \"x $y\"").unwrap(),
            vec!["grep", "-r", "a;b|c", "x $y"]
        );
        assert_eq!(unix("echo a\\ b").unwrap(), vec!["echo", "a b"]);
        assert_eq!(unix("echo '' \"\"").unwrap(), vec!["echo", "", ""]);
        assert_eq!(unix("  ls   -la  ").unwrap(), vec!["ls", "-la"]);
        assert!(unix("echo 'unterminated").is_err());
        assert!(unix("echo \"unterminated").is_err());
        assert!(unix("echo trailing\\").is_err());
    }

    #[test]
    fn tokenize_windows_paths_keep_backslashes() {
        // Windows mode: backslash is a path separator, never an
        // escape outside double quotes.
        let win = |cmd: &str| tokenize_with(cmd, true);
        assert_eq!(
            win(r"C:\Windows\System32\ping.exe -n 1 127.0.0.1").unwrap(),
            vec![r"C:\Windows\System32\ping.exe", "-n", "1", "127.0.0.1"]
        );
        // Quoted path with spaces.
        assert_eq!(
            win(r#""C:\Program Files\Tools\ping.exe" -n 1"#).unwrap(),
            vec![r"C:\Program Files\Tools\ping.exe", "-n", "1"]
        );
        // Backslash path arguments stay intact.
        assert_eq!(
            win(r"findstr hello C:\a\b.txt").unwrap(),
            vec!["findstr", "hello", r"C:\a\b.txt"]
        );
        // Trailing backslash is a directory path, not an error.
        assert_eq!(win(r"tree C:\dir\").unwrap(), vec!["tree", r"C:\dir\"]);
        // Inside double quotes only \" and \\ escape; \W etc. are
        // kept verbatim, and a quoted trailing backslash is doubled.
        assert_eq!(
            win(r#""C:\Windows\ping.exe""#).unwrap(),
            vec![r"C:\Windows\ping.exe"]
        );
        assert_eq!(win(r#""C:\dir\\""#).unwrap(), vec![r"C:\dir\"]);
        assert_eq!(win(r#"echo "a\"b""#).unwrap(), vec!["echo", r#"a"b"#]);
        // Single quotes keep their literal meaning.
        assert_eq!(
            win(r"findstr 'a;b' C:\a.txt").unwrap(),
            vec!["findstr", "a;b", r"C:\a.txt"]
        );
        assert!(win("echo 'unterminated").is_err());
        assert!(win("echo \"unterminated").is_err());
    }

    #[test]
    fn tokenize_rejects_metacharacters() {
        for cmd in [
            "echo hi; rm x",
            "echo hi && echo bye",
            "echo hi | cat",
            "echo hi > file",
            "cat < file",
            "echo `id`",
            "echo $(id)",
            "echo $HOME",
            "ls *.txt",
            "ls ~/",
            "echo hi\necho bye",
            "(echo hi)",
            "echo {a,b}",
        ] {
            assert!(
                tokenize_with(cmd, false).is_err(),
                "{cmd:?} should be rejected (unix)"
            );
            assert!(
                tokenize_with(cmd, true).is_err(),
                "{cmd:?} should be rejected (windows)"
            );
        }
        // Windows paths do not smuggle metacharacters past the gate.
        for cmd in [
            r"C:\Windows\System32\ping.exe -n 1 127.0.0.1 & calc",
            r"ping 127.0.0.1 | findstr Reply",
            r"findstr x C:\a.txt > C:\b.txt",
            "ping $(hostname)",
        ] {
            assert!(
                tokenize_with(cmd, true).is_err(),
                "{cmd:?} should be rejected (windows)"
            );
        }
    }

    #[test]
    fn gate_windows_full_path_basename_match() {
        let cfg = ShellSafetyConfig {
            mode: ShellMode::Allowlist,
            allowed_commands: vec!["ping".to_string(), "findstr".to_string()],
            denied_commands: vec![],
        };
        // Full .exe path matches by basename (case-insensitive).
        assert_eq!(
            gate_command_with(r"C:\Windows\System32\ping.exe -n 1 127.0.0.1", &cfg, true).unwrap(),
            GatedCommand::Argv(vec![
                r"C:\Windows\System32\ping.exe".to_string(),
                "-n".to_string(),
                "1".to_string(),
                "127.0.0.1".to_string(),
            ])
        );
        assert!(gate_command_with(r"C:\Windows\System32\PING.EXE -n 1", &cfg, true).is_ok());
        assert!(gate_command_with(r#""C:\Program Files\Tools\ping.exe" -n 1"#, &cfg, true).is_ok());
        assert_eq!(
            command_basename_with(r"C:\Windows\System32\ping.exe", true),
            "ping"
        );
        // Non-listed Windows programs and cmd built-ins stay rejected.
        assert!(gate_command_with("notepad C:\\a.txt", &cfg, true).is_err());
        assert!(gate_command_with("cmd /C dir", &cfg, true).is_err());
        assert!(gate_command_with("echo hi", &cfg, true).is_err());
    }

    #[test]
    fn gate_allowlist_basename_and_empty_list() {
        let cfg = allowlist_cfg();
        assert_eq!(
            gate_command("echo hi", &cfg).unwrap(),
            GatedCommand::Argv(vec!["echo".to_string(), "hi".to_string()])
        );
        assert!(gate_command("/bin/echo hi", &cfg).is_ok());
        assert!(gate_command("curl http://example.com", &cfg).is_err());
        assert!(gate_command("sh -c id", &cfg).is_err());
        assert!(gate_command("git status", &cfg).is_err());
        assert!(gate_command("", &cfg).is_err());
        let empty = ShellSafetyConfig {
            mode: ShellMode::Allowlist,
            allowed_commands: vec![],
            denied_commands: vec![],
        };
        assert!(gate_command("echo hi", &empty).is_err());
    }

    #[test]
    fn gate_denied_commands_win_over_allowlist_and_unrestricted() {
        // Allowlist mode: denied wins over allowed, by basename.
        let cfg = ShellSafetyConfig {
            mode: ShellMode::Allowlist,
            allowed_commands: vec!["echo".to_string(), "rm".to_string()],
            denied_commands: vec!["rm".to_string()],
        };
        assert!(gate_command("rm -rf x", &cfg).is_err());
        assert!(gate_command("/usr/bin/rm -rf x", &cfg).is_err());
        assert!(gate_command("echo hi", &cfg).is_ok());
        // Unrestricted mode: everything runs except denied commands,
        // including after ; and behind sudo; arguments are not checked.
        let unrestricted = ShellSafetyConfig {
            mode: ShellMode::Unrestricted,
            allowed_commands: vec![],
            denied_commands: vec!["rm".to_string()],
        };
        assert!(gate_command("echo hi; rm -rf x", &unrestricted).is_err());
        assert!(gate_command("sudo rm -rf x", &unrestricted).is_err());
        assert!(gate_command("echo hi && rm x", &unrestricted).is_err());
        assert_eq!(
            gate_command("echo rm", &unrestricted).unwrap(),
            GatedCommand::Shell("echo rm".to_string())
        );
        assert!(gate_command("echo hi | cat", &unrestricted).is_ok());
        // Windows mode: .exe stripped, case-insensitive.
        let win = ShellSafetyConfig {
            mode: ShellMode::Unrestricted,
            allowed_commands: vec![],
            denied_commands: vec!["rm".to_string()],
        };
        assert!(gate_command_with(r"C:\Windows\System32\RM.EXE x", &win, true).is_err());
    }

    #[test]
    fn gate_deny_and_unrestricted() {
        let deny = ShellSafetyConfig {
            mode: ShellMode::Deny,
            allowed_commands: vec!["echo".to_string()],
            denied_commands: vec![],
        };
        assert!(gate_command("echo hi", &deny).is_err());
        let unrestricted = ShellSafetyConfig {
            mode: ShellMode::Unrestricted,
            allowed_commands: vec![],
            denied_commands: vec![],
        };
        assert_eq!(
            gate_command("echo hi | cat; id", &unrestricted).unwrap(),
            GatedCommand::Shell("echo hi | cat; id".to_string())
        );
    }

    #[test]
    fn spawn_not_found_blames_the_missing_path() {
        // Missing working_dir is blamed even when a program is named.
        assert_eq!(
            spawn_not_found_blame(Some("echo"), Some("/no/such/dir"), false),
            Some("/no/such/dir")
        );
        // Existing working_dir: the program is the missing piece
        // (the Windows misreport this fixes).
        assert_eq!(
            spawn_not_found_blame(Some("echo"), Some("/tmp"), true),
            Some("echo")
        );
        // No working_dir: blame the program; neither known: no blame.
        assert_eq!(
            spawn_not_found_blame(Some("echo"), None, false),
            Some("echo")
        );
        assert_eq!(spawn_not_found_blame(None, Some("/tmp"), true), None);
        assert_eq!(spawn_not_found_blame(None, None, false), None);
    }

    #[test]
    fn spawn_failure_names_program_not_existing_working_dir() {
        let redactor = Redactor::new("/home/test", "/srv", "");
        let dir = std::env::temp_dir();
        let argv = vec!["pcms-no-such-program-xyzzy".to_string()];
        match run_argv_blocking(
            &argv,
            Duration::from_secs(5),
            Some(dir.to_str().unwrap()),
            1024,
            &redactor,
        ) {
            ShellRun::SpawnFailed(msg) => {
                assert!(msg.contains("FileNotFoundError"), "{msg}");
                assert!(msg.contains("pcms-no-such-program-xyzzy"), "{msg}");
            }
            ShellRun::Done(_) => panic!("missing program must fail to spawn"),
        }
        // And a missing working_dir is still blamed for a real program.
        let argv = vec!["echo".to_string(), "hi".to_string()];
        match run_argv_blocking(
            &argv,
            Duration::from_secs(5),
            Some("/definitely/not/here/xyzzy"),
            1024,
            &redactor,
        ) {
            ShellRun::SpawnFailed(msg) => {
                assert!(msg.contains("/definitely/not/here/xyzzy"), "{msg}");
            }
            ShellRun::Done(_) => panic!("missing working_dir must fail to spawn"),
        }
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
