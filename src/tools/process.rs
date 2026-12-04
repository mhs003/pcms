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

use crate::config::ProcessSafetyConfig;
use crate::process_registry::{
    entry_is_running, entry_is_same_process, pid_is_alive, process_start_time_ticks, ProcEntry,
};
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

/// True iff `pid` is in this server's own process group (Unix).
/// `start_process` jobs are spawned in their own process group, so a
/// tracked job tree is never in the server's group; anything that is
/// (the server's siblings, its launcher, a crafted registry entry)
/// must never be signalled. Windows has no process groups in this
/// sense: self + tracked-only is the protection there.
#[cfg(unix)]
fn pid_in_own_process_group(pid: u32) -> bool {
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    pgid > 0 && pgid == unsafe { libc::getpgrp() }
}

#[cfg(not(unix))]
fn pid_in_own_process_group(_pid: u32) -> bool {
    false
}

/// A PID that must never be signalled as part of a tracked tree:
/// PID 1 / below, the server itself, or a member of the server's
/// process group.
fn protected_target(pid: u32) -> bool {
    pid <= 1 || pid == std::process::id() || pid_in_own_process_group(pid)
}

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
        // Exclude the server itself / PID 1 defensively. Not the
        // process-group filter: shell_exec children share the
        // server's group, and this path only ever targets a tree
        // this server spawned for one shell_exec call.
        let mut targets: Vec<u32> = descendant_pids(pid)
            .into_iter()
            .filter(|p| *p > 1 && *p != std::process::id())
            .collect();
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
            state.redactor.sanitize_log(&msg)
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
    if let Some(dir) = &working_dir {
        if let Err(msg) = crate::safety::check_path(
            state,
            std::path::Path::new(dir),
            crate::safety::PathAccess::Write,
        ) {
            return err_dict(state.redactor.sanitize(&msg));
        }
    }
    // [safety.shell] gate, before any temp file is created.
    let gated = match crate::tools::shell::gate_command(&command, &state.config.safety.shell) {
        Ok(g) => g,
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };

    // Count cap under the registry lock (GC dead/reused entries
    // first), held across the spawn so concurrent starts cannot race
    // past `[safety.process] max_processes`.
    let mut reg = state.registry.lock().await;
    reg.gc_dead();
    let max_processes = state.config.safety.process.max_processes;
    if reg.entries.len() >= max_processes {
        return err_dict(format!(
            "Too many background processes ({} tracked, max {max_processes}); \
             kill or wait for one to finish first",
            reg.entries.len()
        ));
    }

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
        let program = match &gated {
            crate::tools::shell::GatedCommand::Shell(_) => {
                if cfg!(windows) {
                    "cmd.exe".to_string()
                } else {
                    "sh".to_string()
                }
            }
            crate::tools::shell::GatedCommand::Argv(argv) => argv[0].clone(),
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
        // Own process group (Unix): the job tree is then never in the
        // server's group, which is what lets kill_process refuse
        // server-group members outright without refusing its own jobs.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        // Parent closes its copies right after spawn (child inherits the
        // descriptors); the File values drop at the end of this closure.
        drop(out_file);
        drop(err_file);
        match cmd.spawn() {
            Ok(child) => {
                // Capture identity immediately: start time + PID pins
                // this exact process against later PID reuse.
                let ticks = process_start_time_ticks(child.id());
                Ok((child.id(), out_path, err_path, child, ticks))
            }
            Err(e) => {
                let _ = std::fs::remove_file(&out_path);
                let _ = std::fs::remove_file(&err_path);
                // Spawn failure IS caught here (unlike shell_exec, spec §5.6).
                let msg = if e.kind() == std::io::ErrorKind::NotFound {
                    crate::tools::shell::spawn_not_found_message(
                        &redactor,
                        Some(&program),
                        working_dir.as_deref(),
                        &e,
                    )
                } else {
                    io_error_string(&redactor, &e, working_dir.as_deref())
                };
                Err(msg)
            }
        }
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("start_process failed: {e}")))?;

    let (pid, out_path, err_path, child, start_time_ticks) = match spawned {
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
        start_time_ticks,
    };
    reg.insert(entry);
    persist_failure(state, &reg);
    drop(reg);
    let audit = if command.chars().count() <= 200 {
        command.clone()
    } else {
        command.chars().take(200).collect()
    };
    tracing::info!(
        "start_process pid={pid} cmd='{}'",
        state.redactor.sanitize_log(&audit)
    );
    ok_dict(serde_json::json!({"pid": pid, "command": command}))
}

/// Why a running job violates `[safety.process]` caps, if it does.
/// Pure: sizes/age are gathered by the watcher.
fn cap_violation(
    stdout_len: u64,
    stderr_len: u64,
    age_secs: Option<u64>,
    cfg: &ProcessSafetyConfig,
) -> Option<&'static str> {
    if stdout_len > cfg.output_disk_cap_bytes || stderr_len > cfg.output_disk_cap_bytes {
        return Some("output disk cap exceeded");
    }
    if let Some(age) = age_secs {
        if age > cfg.ttl_secs {
            return Some("process TTL exceeded");
        }
    }
    None
}

fn entry_age_secs(entry: &ProcEntry) -> Option<u64> {
    let started = chrono::DateTime::parse_from_rfc3339(&entry.started_at).ok()?;
    let age = chrono::Utc::now().signed_duration_since(started.with_timezone(&chrono::Utc));
    u64::try_from(age.num_seconds()).ok()
}

/// One watcher pass: kill (tree) every running, identity-verified
/// job over its disk cap or TTL, then drop its registry entry and
/// temp files. Legacy entries without a start time are never killed
/// by the watcher (identity unverifiable — same fail-closed rule as
/// `kill_process`); they are logged and left tracked.
async fn enforce_process_caps(state: &AppState) {
    let cfg = state.config.safety.process.clone();
    let entries: Vec<ProcEntry> = {
        let reg = state.registry.lock().await;
        reg.entries.values().cloned().collect()
    };
    for entry in entries {
        if !entry_is_running(&entry) {
            continue;
        }
        let stdout_len = std::fs::metadata(&entry.stdout_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let stderr_len = std::fs::metadata(&entry.stderr_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let Some(reason) = cap_violation(stdout_len, stderr_len, entry_age_secs(&entry), &cfg)
        else {
            continue;
        };
        if entry.start_time_ticks.is_none() {
            tracing::warn!(
                "process watcher: pid={} over cap ({reason}) but identity unverifiable (legacy entry); not killing",
                entry.pid
            );
            continue;
        }
        if !entry_is_same_process(&entry) {
            continue; // exited / PID reused since the snapshot
        }
        tracing::warn!(
            "process watcher: killing pid={} ({reason}; stdout={stdout_len} stderr={stderr_len})",
            entry.pid
        );
        let pid = entry.pid;
        let redactor: Arc<Redactor> = state.redactor.clone();
        let _ = tokio::task::spawn_blocking(move || kill_sequence(pid, true, &redactor)).await;
        {
            let mut reg = state.registry.lock().await;
            // Drop only if still the same tracked job.
            if reg.entries.get(&pid).map(|e| e.start_time_ticks) == Some(entry.start_time_ticks) {
                reg.remove(pid);
                persist_failure(state, &reg);
            }
        }
        let mut map = handles().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = map.remove(&pid) {
            let _ = child.try_wait();
        }
    }
}

/// Background watcher enforcing `[safety.process]` disk/TTL caps,
/// polling every 5 s. Spawned by `server::run`.
pub async fn watch_process_caps(state: AppState) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    loop {
        tick.tick().await;
        enforce_process_caps(&state).await;
    }
}

/// Startup orphan sweep: delete `pcms-*.out.txt` / `pcms-*.err.txt`
/// files in `dir` older than the TTL that no registry entry points
/// at (left behind by a crashed/killed server). Bounded: examines at
/// most 10,000 directory entries and deletes at most 1,000 files.
/// Returns the number deleted.
pub fn sweep_orphan_outputs(
    dir: &std::path::Path,
    registered: &std::collections::HashSet<std::path::PathBuf>,
    ttl_secs: u64,
    now: std::time::SystemTime,
) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut deleted = 0usize;
    for entry in rd.take(10_000).flatten() {
        if deleted >= 1_000 {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("pcms-")
            && (name.ends_with(".out.txt") || name.ends_with(".err.txt")))
        {
            continue;
        }
        let path = entry.path();
        if registered.contains(&path) {
            continue;
        }
        let Ok(md) = entry.metadata() else { continue };
        if !md.is_file() {
            continue;
        }
        let Ok(modified) = md.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age.as_secs() > ttl_secs && std::fs::remove_file(&path).is_ok() {
            deleted += 1;
        }
    }
    deleted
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
    // Running = alive and not a reused PID (start-time mismatch).
    let running = entry_is_running(&entry);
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

/// What `kill_process` may do with a target, decided purely from
/// already-gathered facts so the policy is unit-testable without
/// signalling anything.
#[derive(Debug, PartialEq, Eq)]
enum KillDecision {
    /// Tracked, identity-verified job: kill its whole tree.
    KillTree,
    /// Untracked but explicitly allowed: kill this PID alone.
    KillSingle,
    /// Refuse; keep any registry entry.
    Deny(String),
    /// Refuse and drop the registry entry (PID reused / stale).
    DropEntryDeny(String),
    /// No such (live) process; drop any stale entry.
    NoSuchProcess,
}

/// Kill policy (fail closed):
/// - PID <= 1, the server itself, and (Unix) members of the server's
///   process group are always refused, tracked or not, even with
///   `allow_untracked`.
/// - Tracked jobs are killed as a tree only when the live process's
///   start time matches the captured one. A mismatch means the job
///   exited and the PID was reused: refuse and drop the entry. A
///   legacy entry without a start time cannot be verified: refuse
///   (restart the job) and keep the entry so output stays readable.
/// - Untracked PIDs are refused unless `[safety.kill]
///   allow_untracked = true`, and then killed alone, never as a tree.
fn kill_decision(
    pid_arg: i64,
    own_pid: u32,
    entry: Option<&ProcEntry>,
    alive: bool,
    current_ticks: Option<u64>,
    in_own_pgrp: bool,
    allow_untracked: bool,
) -> KillDecision {
    if pid_arg <= 1 {
        return KillDecision::Deny(format!(
            "Refusing to kill PID {pid_arg}: PID 1 and below are never killable"
        ));
    }
    let pid = pid_arg as u32;
    if pid == own_pid {
        return KillDecision::Deny(format!(
            "Refusing to kill PID {pid}: that is the pcms server itself"
        ));
    }
    if !alive {
        return KillDecision::NoSuchProcess;
    }
    match entry {
        Some(e) => {
            match e.start_time_ticks {
                None => {
                    return KillDecision::Deny(format!(
                        "Refusing to kill PID {pid}: this job was tracked before \
                         process-identity verification existed, so it cannot be \
                         verified that this PID is still the tracked job (it may \
                         have been reused). Restart the job via start_process to \
                         kill it safely."
                    ));
                }
                Some(ticks) => match current_ticks {
                    Some(now) if now == ticks => {}
                    Some(_) => {
                        return KillDecision::DropEntryDeny(format!(
                            "Refusing to kill PID {pid}: the tracked job has \
                             exited and its PID was reused by a different \
                             process; dropping the stale registry entry."
                        ));
                    }
                    None => {
                        return KillDecision::Deny(format!(
                            "Refusing to kill PID {pid}: its identity could \
                             not be verified."
                        ));
                    }
                },
            }
            if in_own_pgrp {
                return KillDecision::Deny(format!(
                    "Refusing to kill PID {pid}: it is in the pcms server's \
                     process group"
                ));
            }
            KillDecision::KillTree
        }
        None => {
            if in_own_pgrp {
                return KillDecision::Deny(format!(
                    "Refusing to kill PID {pid}: it is in the pcms server's \
                     process group"
                ));
            }
            if !allow_untracked {
                return KillDecision::Deny(format!(
                    "Refusing to kill PID {pid}: it was not started via \
                     start_process. Set [safety.kill] allow_untracked = true \
                     in conf.toml to allow killing untracked PIDs."
                ));
            }
            KillDecision::KillSingle
        }
    }
}

pub async fn kill_process(args: &Value, state: &AppState) -> ToolResult {
    let pid_arg = arg_i64(args, "pid", 0);
    if pid_arg > u32::MAX as i64 {
        return err_dict(format!("No process with PID {pid_arg}"));
    }
    let pid = pid_arg.max(0) as u32;
    let entry = {
        let reg = state.registry.lock().await;
        reg.entries.get(&pid).cloned()
    };
    let alive = pid > 1 && pid_is_alive(pid);
    let current_ticks = if alive {
        process_start_time_ticks(pid)
    } else {
        None
    };
    let decision = kill_decision(
        pid_arg,
        std::process::id(),
        entry.as_ref(),
        alive,
        current_ticks,
        pid > 1 && pid_in_own_process_group(pid),
        state.config.safety.kill.allow_untracked,
    );
    let tree = match decision {
        KillDecision::KillTree => true,
        KillDecision::KillSingle => false,
        KillDecision::Deny(msg) => return err_dict(msg),
        KillDecision::DropEntryDeny(msg) => {
            let mut reg = state.registry.lock().await;
            reg.remove(pid);
            persist_failure(state, &reg);
            return err_dict(msg);
        }
        KillDecision::NoSuchProcess => {
            // Unknown/dead PID: drop any stale registry entry and
            // re-save (spec §5.8, preserved).
            let mut reg = state.registry.lock().await;
            reg.remove(pid);
            persist_failure(state, &reg);
            return err_dict(format!("No process with PID {pid}"));
        }
    };
    let redactor: Arc<Redactor> = state.redactor.clone();
    let outcome = tokio::task::spawn_blocking(move || -> Result<(usize, bool), String> {
        // Terminate all targets, wait 5 s, SIGKILL the survivors, wait
        // 5 s more. force_killed = any alive after the first wait.
        kill_sequence(pid, tree, &redactor)
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("kill_process failed: {e}")))?;
    let (processes, force_killed) = match outcome {
        Ok(v) => v,
        Err(msg) => return err_dict(msg),
    };
    // Registry cleanup on success (dropping an untracked PID is a
    // no-op). Also drop the in-memory handle, reaping the child so no
    // zombie is left behind.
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
/// size of the target-list snapshot. `tree` is true only for a
/// tracked, identity-verified job: its descendants (deepest first,
/// excluding PID 1, the server, and server-process-group members)
/// plus itself. An allowed untracked PID is targeted alone. On Unix
/// this uses SIGTERM/SIGKILL; on Windows `taskkill` without/with
/// `/F`, and `/T` (tree) only for tracked jobs.
fn kill_sequence(pid: u32, tree: bool, redactor: &Redactor) -> Result<(usize, bool), String> {
    let targets: Vec<u32> = if tree {
        let mut desc: Vec<u32> = descendant_pids(pid)
            .into_iter()
            .filter(|p| !protected_target(*p))
            .collect();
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
        // taskkill without /F asks the target to exit; with /F forces
        // it. /T (whole tree) only for tracked jobs.
        let mut cmd = Command::new("taskkill");
        if tree {
            cmd.arg("/T");
        }
        let _ = cmd
            .args(["/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let alive = wait_for_death(&targets, Duration::from_secs(5));
        let force_killed = !alive.is_empty();
        if force_killed {
            let mut cmd = Command::new("taskkill");
            cmd.arg("/F");
            if tree {
                cmd.arg("/T");
            }
            let _ = cmd
                .args(["/PID", &pid.to_string()])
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

    fn entry_with_ticks(pid: u32, ticks: Option<u64>) -> ProcEntry {
        ProcEntry {
            pid,
            command: "sleep 20".to_string(),
            stdout_path: String::new(),
            stderr_path: String::new(),
            started_at: "2026-12-01T00:00:00+00:00".to_string(),
            start_time_ticks: ticks,
        }
    }

    #[test]
    fn kill_decision_policy() {
        let own = 4242;
        // Protected PIDs always refused, even allow_untracked.
        for pid in [-1i64, 0, 1] {
            assert!(matches!(
                kill_decision(pid, own, None, true, None, false, true),
                KillDecision::Deny(_)
            ));
        }
        assert!(matches!(
            kill_decision(own as i64, own, None, true, None, false, true),
            KillDecision::Deny(_)
        ));
        // Server process-group member refused even when allowed.
        assert!(matches!(
            kill_decision(777, own, None, true, None, true, true),
            KillDecision::Deny(_)
        ));
        // Untracked: refused by default, single kill when allowed.
        assert!(matches!(
            kill_decision(777, own, None, true, None, false, false),
            KillDecision::Deny(_)
        ));
        assert_eq!(
            kill_decision(777, own, None, true, None, false, true),
            KillDecision::KillSingle
        );
        // Dead: no such process (stale-entry cleanup path).
        assert_eq!(
            kill_decision(777, own, None, false, None, false, false),
            KillDecision::NoSuchProcess
        );
        // Tracked + matching ticks: tree kill.
        let e = entry_with_ticks(777, Some(100));
        assert_eq!(
            kill_decision(777, own, Some(&e), true, Some(100), false, false),
            KillDecision::KillTree
        );
        // Tracked + wrong ticks: PID reused, refuse and drop entry.
        assert!(matches!(
            kill_decision(777, own, Some(&e), true, Some(101), false, false),
            KillDecision::DropEntryDeny(_)
        ));
        // Legacy entry: fail closed with a restart message, keep entry.
        let legacy = entry_with_ticks(777, None);
        match kill_decision(777, own, Some(&legacy), true, Some(100), false, false) {
            KillDecision::Deny(msg) => assert!(msg.contains("Restart the job"), "{msg}"),
            other => panic!("legacy entry must be denied, got {other:?}"),
        }
    }

    #[test]
    fn cap_violation_disk_and_ttl() {
        let cfg = ProcessSafetyConfig {
            max_processes: 2,
            output_disk_cap_bytes: 100,
            ttl_secs: 60,
        };
        assert_eq!(cap_violation(100, 100, Some(60), &cfg), None);
        assert_eq!(
            cap_violation(101, 0, Some(0), &cfg),
            Some("output disk cap exceeded")
        );
        assert_eq!(
            cap_violation(0, 101, None, &cfg),
            Some("output disk cap exceeded")
        );
        assert_eq!(
            cap_violation(0, 0, Some(61), &cfg),
            Some("process TTL exceeded")
        );
        assert_eq!(cap_violation(0, 0, None, &cfg), None);
    }

    #[test]
    fn orphan_sweep_only_old_unregistered_matching() {
        let dir = std::env::temp_dir().join("pcms-orphan-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "pcms-1-111.out.txt",
            "pcms-2-222.err.txt",
            "pcms-3-333.out.txt",
            "other.out.txt",
            "pcms-4-444.txt",
        ] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let registered: std::collections::HashSet<PathBuf> =
            [dir.join("pcms-3-333.out.txt")].into_iter().collect();
        // Fresh files, short TTL window: nothing is old enough.
        let n = sweep_orphan_outputs(&dir, &registered, 3600, std::time::SystemTime::now());
        assert_eq!(n, 0);
        // Two hours later with a 1 h TTL: the two unregistered
        // matching files go; registered and non-matching stay.
        let later = std::time::SystemTime::now() + Duration::from_secs(7200);
        let n = sweep_orphan_outputs(&dir, &registered, 3600, later);
        assert_eq!(n, 2);
        assert!(!dir.join("pcms-1-111.out.txt").exists());
        assert!(!dir.join("pcms-2-222.err.txt").exists());
        assert!(dir.join("pcms-3-333.out.txt").exists());
        assert!(dir.join("other.out.txt").exists());
        assert!(dir.join("pcms-4-444.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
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
