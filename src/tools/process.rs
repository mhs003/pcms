//! `start_process` / `get_process_output` / `kill_process` (spec §5.6–§5.8).
//!
//! The on-disk registry lives in `crate::process_registry`; the in-memory
//! `Popen` handles that let `get_process_output` report an exit code live
//! in the `HANDLES` map below (never persisted — after a server restart a
//! tracked job's exit code is unknowable and stays `null`, spec §5.7).
//!
//! DECISIONS (spec §13 item 11 — `tail_lines` edges are unpinned):
//! Python slices `lines[-n:]`, so `tail_lines=0` yields the WHOLE file
//! (`lines[-0:]` is `lines[0:]`) and negative values slice from the front.
//! That is a slicing quirk, not an intended semantic; this port clamps
//! `tail_lines` to `>= 0` and treats 0 as "no lines". Recorded here.

use crate::process_registry::{pid_is_alive, ProcEntry};
use crate::redact::Redactor;
use crate::server::AppState;
use crate::tools::{arg_i64, arg_opt_str, arg_str, err_dict, io_error_string, ok_dict, ToolResult};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
#[cfg(test)]
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// In-memory child handles, keyed by PID. Only `start_process` inserts;
/// `get_process_output` (reap) and `kill_process` remove.
static HANDLES: OnceLock<Mutex<HashMap<u32, Child>>> = OnceLock::new();

fn handles() -> &'static Mutex<HashMap<u32, Child>> {
    HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// All descendant PIDs of `pid` (children, grandchildren, ...), deepest
/// last. Unix reads `/proc/*/stat` (ppid is the field after the comm
/// field, which may itself contain parens/spaces); Windows walks the
/// sysinfo process table.
pub(crate) fn descendant_pids(pid: u32) -> Vec<u32> {
    #[cfg(unix)]
    {
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Ok(child_pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if let Ok(stat) = std::fs::read_to_string(format!("/proc/{child_pid}/stat")) {
                    if let Some(close) = stat.rfind(')') {
                        let rest = &stat[close + 1..];
                        if let Some(ppid) = rest
                            .split_whitespace()
                            .nth(1)
                            .and_then(|s| s.parse::<u32>().ok())
                        {
                            children.entry(ppid).or_default().push(child_pid);
                        }
                    }
                }
            }
        }
        // Breadth-first walk; the result is ordered shallow → deep, so
        // callers that need deepest-first reverse it.
        let mut out = Vec::new();
        let mut queue = vec![pid];
        while let Some(p) = queue.pop() {
            if let Some(kids) = children.get(&p) {
                for kid in kids {
                    out.push(*kid);
                    queue.push(*kid);
                }
            }
        }
        out
    }
    #[cfg(not(unix))]
    {
        use sysinfo::{Pid, System};
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (p, proc) in sys.processes() {
            if let Some(parent) = proc.parent() {
                children
                    .entry(parent.as_u32())
                    .or_default()
                    .push(p.as_u32());
            }
        }
        let mut out = Vec::new();
        let mut queue = vec![pid];
        while let Some(p) = queue.pop() {
            if let Some(kids) = children.get(&p) {
                for kid in kids {
                    out.push(*kid);
                    queue.push(*kid);
                }
            }
        }
        let _ = Pid::from_u32(0);
        out
    }
}

/// Send `sig` to one PID, ignoring "no such process". Returns the io error
/// for any other failure (e.g. permission denied).
#[cfg(unix)]
pub(crate) fn signal_pid(pid: u32, sig: libc::c_int) -> Result<(), std::io::Error> {
    let r = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if r == 0 {
        Ok(())
    } else {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(e)
        }
    }
}

/// SIGKILL a whole process tree: descendants deepest-first, then the
/// process itself. Processes that already vanished are ignored. Used by
/// `shell_exec` on timeout and by `kill_process` for the force path.
pub(crate) fn kill_tree_sigkill(pid: u32) {
    #[cfg(unix)]
    {
        let mut targets = descendant_pids(pid);
        targets.reverse();
        targets.push(pid);
        for p in targets {
            let _ = signal_pid(p, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        // taskkill /F /T kills the process tree; ignore its exit status
        // (a vanished PID is not an error here).
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Wait up to `timeout` for every PID in `pids` to stop being alive.
/// Returns the PIDs still alive afterwards.
fn wait_for_death(pids: &[u32], timeout: Duration) -> Vec<u32> {
    let deadline = Instant::now() + timeout;
    loop {
        let alive: Vec<u32> = pids.iter().copied().filter(|p| pid_is_alive(*p)).collect();
        if alive.is_empty() || Instant::now() >= deadline {
            return alive;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn persist_failure(state: &AppState, registry: &crate::process_registry::ProcessRegistry) {
    if let Err(msg) = registry.save() {
        tracing::error!(
            "Failed to persist process registry: {}",
            state.redactor.sanitize(&msg)
        );
    }
}

fn utc_now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.6f+00:00")
        .to_string()
}

pub async fn start_process(args: &Value, state: &AppState) -> ToolResult {
    let command = arg_str(args, "command", "").to_string();
    let working_dir = arg_opt_str(args, "working_dir").map(|s| s.to_string());
    let redactor: Arc<Redactor> = state.redactor.clone();
    // [safety.shell] gate, before any temp file is created.
    let gated = match crate::tools::shell::gate_command(&command, &state.config.safety.shell) {
        Ok(g) => g,
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };

    // Spawn on a blocking thread: create the two temp files first, then
    // spawn with the child's stdout/stderr wired to them (Python:
    // NamedTemporaryFile(delete=False, suffix=".out.txt"/".err.txt")).
    let spawned = tokio::task::spawn_blocking(move || {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir();
        let out_path = tmp.join(format!("pcms-{n}-{stamp}.out.txt"));
        let err_path = tmp.join(format!("pcms-{n}-{stamp}.err.txt"));
        let out_file = match std::fs::File::create(&out_path) {
            Ok(f) => f,
            Err(e) => {
                return Err(io_error_string(
                    &redactor,
                    &e,
                    Some(&out_path.to_string_lossy()),
                ))
            }
        };
        let err_file = match std::fs::File::create(&err_path) {
            Ok(f) => f,
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                return Err(io_error_string(
                    &redactor,
                    &e,
                    Some(&err_path.to_string_lossy()),
                ));
            }
        };
        let mut cmd = match &gated {
            crate::tools::shell::GatedCommand::Shell(command) => {
                #[cfg(windows)]
                let c = {
                    let mut c = Command::new("cmd.exe");
                    c.arg("/C").arg(command);
                    c
                };
                #[cfg(not(windows))]
                let c = {
                    let mut c = Command::new("sh");
                    c.arg("-c").arg(command);
                    c
                };
                c
            }
            crate::tools::shell::GatedCommand::Argv(argv) => {
                let mut c = Command::new(&argv[0]);
                c.args(&argv[1..]);
                c
            }
        };
        if let Some(dir) = &working_dir {
            cmd.current_dir(dir);
        }
        let out_stdio = match out_file.try_clone() {
            Ok(f) => Stdio::from(f),
            Err(e) => return Err(io_error_string(&redactor, &e, None)),
        };
        let err_stdio = match err_file.try_clone() {
            Ok(f) => Stdio::from(f),
            Err(e) => return Err(io_error_string(&redactor, &e, None)),
        };
        cmd.stdout(out_stdio).stderr(err_stdio);
        // Parent closes its copies right after spawn (child inherits the
        // descriptors); the File values drop at the end of this closure.
        drop(out_file);
        drop(err_file);
        match cmd.spawn() {
            Ok(child) => Ok((child.id(), out_path, err_path, child)),
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                let _ = std::fs::remove_file(&err_path);
                // Spawn failure IS caught here (unlike shell_exec, spec §5.6).
                let msg = if e.kind() == std::io::ErrorKind::NotFound {
                    match &working_dir {
                        Some(dir) => redactor.safe_error(
                            "FileNotFoundError",
                            &format!("[Errno 2] No such file or directory: '{dir}'"),
                        ),
                        None => redactor.safe_error("FileNotFoundError", &e.to_string()),
                    }
                } else {
                    io_error_string(&redactor, &e, working_dir.as_deref())
                };
                Err(msg)
            }
        }
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("start_process failed: {e}")))?;

    let (pid, out_path, err_path, child) = match spawned {
        Ok(v) => v,
        Err(msg) => return err_dict(msg),
    };
    handles()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pid, child);
    let entry = ProcEntry {
        pid,
        command: command.clone(),
        stdout_path: out_path.to_string_lossy().into_owned(),
        stderr_path: err_path.to_string_lossy().into_owned(),
        started_at: utc_now_iso(),
    };
    {
        let mut reg = state.registry.lock().await;
        reg.insert(entry);
        persist_failure(state, &reg);
    }
    let audit = if command.chars().count() <= 200 {
        command.clone()
    } else {
        command.chars().take(200).collect()
    };
    tracing::info!("start_process pid={pid} cmd='{audit}'");
    ok_dict(serde_json::json!({"pid": pid, "command": command}))
}

/// Read the last `tail_lines` lines of a temp output file, reading at
/// most `cap` bytes from the end of the file (seek to `len - cap`), so
/// a job that wrote gigabytes cannot make this call buffer it all.
/// When the cap cut into the file, the partial first line is dropped
/// and the result is prefixed with `[output truncated]`. A missing or
/// unreadable file degrades to the marker string (spec §5.7), it does
/// not fail the call. Undecodable bytes are replaced (Python
/// `errors="replace"`). `tail_lines <= 0` returns "" without reading.
fn tail_file(path: &str, tail_lines: i64, cap: u64, redactor: &Redactor) -> String {
    if tail_lines <= 0 {
        return String::new();
    }
    let read = (|| -> Result<(String, bool), std::io::Error> {
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let offset = len.saturating_sub(cap);
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(cap).read_to_end(&mut bytes)?;
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if offset > 0 {
            // The cap cut mid-file: the first line is partial, drop it.
            text = match text.find('\n') {
                Some(i) => text[i + 1..].to_string(),
                None => String::new(),
            };
        }
        Ok((text, offset > 0))
    })();
    match read {
        Ok((text, truncated)) => {
            // Python splitlines() also splits on lone \r, \x0b, \x0c, etc.;
            // Rust lines() splits on \n (stripping a trailing \r). The
            // difference only shows for exotic line separators.
            let lines: Vec<&str> = text.lines().collect();
            let n = tail_lines as usize;
            let start = lines.len().saturating_sub(n);
            let body = lines[start..].join("\n");
            if truncated {
                format!("[output truncated]\n{body}")
            } else {
                body
            }
        }
        Err(e) => format!(
            "[error reading output: {}]",
            io_error_string(redactor, &e, Some(path))
        ),
    }
}

pub async fn get_process_output(args: &Value, state: &AppState) -> ToolResult {
    let pid_arg = arg_i64(args, "pid", 0);
    let tail_lines = arg_i64(args, "tail_lines", 100);
    let pid: u32 = match u32::try_from(pid_arg) {
        Ok(p) => p,
        Err(_) => {
            return err_dict(format!(
                "PID {pid_arg} not tracked. Only processes started via start_process are tracked."
            ));
        }
    };
    let entry = {
        let reg = state.registry.lock().await;
        match reg.entries.get(&pid) {
            Some(e) => e.clone(),
            None => {
                return err_dict(format!(
                    "PID {pid} not tracked. Only processes started via start_process are tracked."
                ));
            }
        }
    };
    let running = pid_is_alive(pid);
    // exit_code: only from the in-memory handle, and only once the process
    // is no longer running (spec §5.7). After a restart there is no handle,
    // so exit_code stays null forever.
    let mut exit_code: Option<Value> = None;
    if !running {
        let mut map = handles().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = map.get_mut(&pid) {
            if let Ok(Some(status)) = child.try_wait() {
                exit_code = Some(serde_json::json!(crate::tools::shell::exit_code_of(
                    &status
                )));
            }
        }
        if exit_code.is_some() {
            map.remove(&pid);
        }
    }
    let redactor: Arc<Redactor> = state.redactor.clone();
    let cap = state.config.max_process_output_bytes;
    let (stdout, stderr) = tokio::task::spawn_blocking(move || {
        (
            tail_file(&entry.stdout_path, tail_lines, cap, &redactor),
            tail_file(&entry.stderr_path, tail_lines, cap, &redactor),
        )
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("get_process_output failed: {e}")))?;
    let result = serde_json::json!({
        "pid": pid,
        "running": running,
        "exit_code": exit_code,
        "command": entry.command,
        "started_at": entry.started_at,
        "stdout": stdout,
        "stderr": stderr,
    });
    // Reap on read: once the caller has seen a dead process's final output,
    // drop the registry entry and its temp files (spec §5.7). The next
    // call for this PID returns the not-tracked error.
    if !running {
        let mut reg = state.registry.lock().await;
        reg.remove(pid);
        persist_failure(state, &reg);
    }
    ok_dict(result)
}

pub async fn kill_process(args: &Value, state: &AppState) -> ToolResult {
    let pid_arg = arg_i64(args, "pid", 0);
    let pid: u32 = match u32::try_from(pid_arg) {
        Ok(p) => p,
        Err(_) => {
            // A negative (or huge) PID names no process; Python's
            // psutil.Process raises NoSuchProcess for it.
            return err_dict(format!("No process with PID {pid_arg}"));
        }
    };
    let tracked = {
        let reg = state.registry.lock().await;
        reg.entries.contains_key(&pid)
    };
    if !pid_is_alive(pid) {
        // Unknown PID: drop any stale registry entry and re-save (spec §5.8).
        let mut reg = state.registry.lock().await;
        reg.remove(pid);
        persist_failure(state, &reg);
        return err_dict(format!("No process with PID {pid}"));
    }
    let redactor: Arc<Redactor> = state.redactor.clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<(usize, bool), String> {
        // Terminate all targets, wait 5 s, SIGKILL the survivors, wait
        // 5 s more. force_killed = any alive after the first wait.
        kill_sequence(pid, tracked, &redactor)
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("kill_process failed: {e}")))?;
    let (processes, force_killed) = match outcome {
        Ok(v) => v,
        Err(msg) => return err_dict(msg),
    };
    // Registry cleanup on success, whether or not the PID was tracked
    // (dropping an untracked PID is a no-op). Also drop the in-memory
    // handle, reaping the child so no zombie is left behind.
    {
        let mut reg = state.registry.lock().await;
        reg.remove(pid);
        persist_failure(state, &reg);
    }
    {
        let mut map = handles().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = map.remove(&pid) {
            let _ = child.try_wait();
        }
    }
    tracing::info!("kill_process pid={pid} processes={processes} force={force_killed}");
    ok_dict(serde_json::json!({
        "pid": pid,
        "killed": true,
        "processes": processes,
        "force_killed": force_killed,
    }))
}

/// The terminate → wait 5 s → kill survivors → wait 5 s sequence (spec
/// §5.8). Returns `(processes, force_killed)` where `processes` is the
/// size of the target-list snapshot. On Unix this uses SIGTERM/SIGKILL;
/// on Windows `taskkill` without/with `/F`.
fn kill_sequence(pid: u32, tracked: bool, redactor: &Redactor) -> Result<(usize, bool), String> {
    let targets: Vec<u32> = if tracked {
        let mut desc = descendant_pids(pid);
        desc.reverse();
        desc.push(pid);
        desc
    } else {
        vec![pid]
    };
    let processes = targets.len();
    #[cfg(unix)]
    {
        for p in &targets {
            if let Err(e) = signal_pid(*p, libc::SIGTERM) {
                // Permission (or other non-vanish) errors fail the call and
                // the registry entry is NOT dropped (spec §5.8).
                return Err(io_error_string(redactor, &e, Some(&p.to_string())));
            }
        }
        let alive = wait_for_death(&targets, Duration::from_secs(5));
        let force_killed = !alive.is_empty();
        if force_killed {
            for p in &alive {
                let _ = signal_pid(*p, libc::SIGKILL);
            }
            let _ = wait_for_death(&alive, Duration::from_secs(5));
        }
        Ok((processes, force_killed))
    }
    #[cfg(not(unix))]
    {
        let _ = redactor;
        // taskkill without /F asks the tree to exit; with /F forces it.
        let _ = Command::new("taskkill")
            .args(["/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let alive = wait_for_death(&targets, Duration::from_secs(5));
        let force_killed = !alive.is_empty();
        if force_killed {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = wait_for_death(&alive, Duration::from_secs(5));
        }
        Ok((processes, force_killed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor() -> Redactor {
        Redactor::new("/home/test", "/srv", "")
    }

    fn temp_output(tag: &str, content: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pcms-tail-test-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.txt");
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn tail_small_file_unchanged() {
        let path = temp_output("small", "one\ntwo\nthree\n");
        let p = path.to_string_lossy();
        assert_eq!(tail_file(&p, 100, 1024, &redactor()), "one\ntwo\nthree");
        assert_eq!(tail_file(&p, 2, 1024, &redactor()), "two\nthree");
    }

    #[test]
    fn tail_zero_or_negative_lines_reads_nothing() {
        let path = temp_output("zero", "one\ntwo\n");
        let p = path.to_string_lossy();
        assert_eq!(tail_file(&p, 0, 1024, &redactor()), "");
        assert_eq!(tail_file(&p, -5, 1024, &redactor()), "");
        // No read at all: even a missing file yields "".
        assert_eq!(tail_file("/definitely/not/here", 0, 1024, &redactor()), "");
    }

    #[test]
    fn tail_bounded_by_cap_and_drops_partial_line() {
        // 100 lines of "lineNNN\n" (8 bytes each = 800 bytes); cap 80
        // bytes lands exactly on a line boundary (offset 720), so the
        // partial-line drop removes the first whole line in the window.
        let content: String = (0..100).map(|i| format!("line{i:03}\n")).collect();
        let path = temp_output("bounded", &content);
        let p = path.to_string_lossy();
        let out = tail_file(&p, 1000, 80, &redactor());
        assert!(out.starts_with("[output truncated]\n"), "out: {out}");
        assert!(out.ends_with("line099"), "out: {out}");
        assert!(!out.contains("line090"), "partial line kept: {out}");
        assert!(out.len() <= 80 + "[output truncated]\n".len());
    }

    #[test]
    fn tail_missing_file_marker_unchanged() {
        let out = tail_file("/definitely/not/here", 10, 1024, &redactor());
        assert!(out.starts_with("[error reading output: "), "out: {out}");
    }
}
