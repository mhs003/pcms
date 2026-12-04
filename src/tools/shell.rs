//! `shell_exec` (spec §5.1), gated by `[safety.shell]`.
//!
//! Default allowlist mode: no shell at all — the command is tokenized,
//! shell metacharacters outside quotes are rejected, argv[0]'s basename
//! must be in `allowed_commands`, and argv is exec'd directly.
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
/// `start_process`). Internal commands never pass through here.
pub(crate) fn gate_command(command: &str, cfg: &ShellSafetyConfig) -> Result<GatedCommand, String> {
    match cfg.mode {
        ShellMode::Deny => {
            Err("shell execution is disabled by [safety.shell] mode = \"deny\"".to_string())
        }
        ShellMode::Unrestricted => Ok(GatedCommand::Shell(command.to_string())),
        ShellMode::Allowlist => {
            let argv = tokenize(command)?;
            let Some(argv0) = argv.first() else {
                return Err("empty command".to_string());
            };
            let base = command_basename(argv0);
            let allowed = cfg
                .allowed_commands
                .iter()
                .any(|entry| command_names_equal(&command_basename(entry), &base));
            if !allowed {
                return Err(format!(
                    "command '{base}' is not in [safety.shell] allowed_commands"
                ));
            }
            Ok(GatedCommand::Argv(argv))
        }
    }
}

/// Basename of a command path (`/bin/echo` → `echo`); on Windows a
/// trailing `.exe` is stripped for matching.
fn command_basename(command: &str) -> String {
    let base = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .to_string();
    #[cfg(windows)]
    {
        if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
            return base[..base.len() - 4].to_string();
        }
    }
    base
}

fn command_names_equal(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

/// Tokenize a command line for allowlist mode. Single/double quotes and
/// backslash escapes are honoured; shell metacharacters outside quotes
/// (`; & | > < \` $ ( ) { } [ ] * ? ~ #` and newlines/control chars)
/// are rejected — when in doubt, reject. The result is exec'd directly
/// as argv, never through a shell, so quoted metacharacters are inert.
pub(crate) fn tokenize(command: &str) -> Result<Vec<String>, String> {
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
                            Some(escaped @ ('"' | '\\' | '$' | '`')) => current.push(escaped),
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
        ShellSafetyConfig::default()
    }

    #[test]
    fn tokenize_quotes_and_escapes() {
        assert_eq!(
            tokenize("echo hello world").unwrap(),
            vec!["echo", "hello", "world"]
        );
        assert_eq!(
            tokenize("grep -r 'a;b|c' \"x $y\"").unwrap(),
            vec!["grep", "-r", "a;b|c", "x $y"]
        );
        assert_eq!(tokenize("echo a\\ b").unwrap(), vec!["echo", "a b"]);
        assert_eq!(tokenize("echo '' \"\"").unwrap(), vec!["echo", "", ""]);
        assert_eq!(tokenize("  ls   -la  ").unwrap(), vec!["ls", "-la"]);
        assert!(tokenize("echo 'unterminated").is_err());
        assert!(tokenize("echo \"unterminated").is_err());
        assert!(tokenize("echo trailing\\").is_err());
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
            assert!(tokenize(cmd).is_err(), "{cmd:?} should be rejected");
        }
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
        };
        assert!(gate_command("echo hi", &empty).is_err());
    }

    #[test]
    fn gate_deny_and_unrestricted() {
        let deny = ShellSafetyConfig {
            mode: ShellMode::Deny,
            allowed_commands: vec!["echo".to_string()],
        };
        assert!(gate_command("echo hi", &deny).is_err());
        let unrestricted = ShellSafetyConfig {
            mode: ShellMode::Unrestricted,
            allowed_commands: vec![],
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
