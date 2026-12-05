//! `pcms` command-line interface (clap derive).
//!
//! Subcommands: `init`, `start`, `status`, `logs`, `stop`, `serve`,
//! `restart`, `rotate-token`, `enable [--now]`, `disable`, `skills`,
//! `update [--check] [--force]`, `tunnel enable|disable|status`.
//! No args prints help.
//!
//! Configuration comes from a single TOML file in the platform config
//! dir (Linux `$XDG_CONFIG_HOME/pcms/conf.toml`, else
//! `~/.config/pcms/conf.toml`; Windows `%APPDATA%\pcms\conf.toml`);
//! see `config`. `init` creates it with a fresh random token.
//! `start` spawns `pcms serve` detached (own process group on Unix,
//! `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` on Windows,
//! stdout/stderr to `<state dir>/run.log`, PID in `<state dir>/run.pid`)
//! and polls `/health` for ~20 s. Runtime state lives in the platform
//! state dir (Linux `$XDG_STATE_HOME/pcms`, else `~/.local/state/pcms/`;
//! Windows `%LOCALAPPDATA%\pcms\`); nothing runtime-written lives in
//! the project checkout.
//!
//! There is deliberately NO daemon/supervisor: no in-process crash-restart
//! loop and no watch-takeover. Restarts come from the OS autostart
//! mechanism only when the user runs `pcms enable` (systemd user unit
//! on Linux, Task Scheduler logon task on Windows). The server's
//! in-process listener rebind-backoff stays inside `serve`.
//!
//! The PID-ownership guard (`is_our_pid`) requires: alive, `comm` is
//! `pcms`, the cmdline points at this `pcms` binary, and (on Unix) the
//! process's working directory is this config's state dir — `serve`
//! runs with cwd set to the state dir, so a `pcms` server from a
//! DIFFERENT config/state home on the same host is not ours (without
//! the cwd check, two homes sharing one binary confused each other's
//! start/stop).

use crate::config::{self, Config};
use crate::process_registry::pid_is_alive;
use crate::redact::Redactor;
use crate::server::{run as serve_server, AppState};
use clap::{CommandFactory, Parser, Subcommand};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

/// Placeholder token — refused by the CLI (not by the server core, which
/// only refuses an empty token). `pcms init` never writes it, but a
/// hand-edited config file could still contain it.
pub const PLACEHOLDER_TOKEN: &str = "change-me-to-a-long-random-string";

/// `pcms` — expose a PC's capabilities as MCP tools over streamable HTTP.
#[derive(Parser)]
#[command(name = "pcms", version, about = "pcms server CLI")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Create the config file with a fresh random token (refuses if it already exists).
    Init,
    /// Start the server detached in the background (default way to run it).
    Start,
    /// Show whether the server is running (exit 0 running, 1 unhealthy, 3 stopped).
    Status,
    /// Print the last 100 lines of the logs, then follow new output.
    Logs,
    /// Stop the running server (SIGTERM then SIGKILL on Unix; taskkill
    /// tree termination on Windows). Refuses (exit 1) when a server is
    /// responding but cannot be identified as this CLI's own.
    Stop,
    /// Run the MCP server in the foreground (what `start` spawns detached;
    /// not the normal way users start it).
    Serve,
    /// Stop, then start. Refuses (exit 1, no second instance) when a
    /// responding server cannot be identified as this CLI's own.
    Restart,
    /// Rotate the bearer token: generate a fresh token, rewrite the
    /// `token` line in conf.toml in place, SIGHUP a running server so
    /// it picks the new token up without restarting (on platforms
    /// without SIGHUP the server's config-file watcher picks it up
    /// within ~2 s instead), and verify the new token works and the
    /// old one is rejected (401). Prints the new token exactly once —
    /// save it now.
    RotateToken,
    /// Enable start-on-login (systemd user unit on Linux, Task
    /// Scheduler logon task on Windows; Windows may require an
    /// elevated terminal).
    Enable {
        /// Also start the service now.
        #[arg(long)]
        now: bool,
    },
    /// Stop and disable start-on-login (the systemd unit file is left
    /// in place on Linux; the Task Scheduler task is deleted on Windows).
    Disable,
    /// Manage the optional public tunnel (OpenTunnel): publish this
    /// server at a stable public HTTPS hostname. Off by default; the
    /// bearer token is still required for every MCP request.
    Tunnel {
        #[command(subcommand)]
        command: TunnelCommands,
    },
    /// Update pcms and pcms-gui to the latest GitHub release, with
    /// an animated progress bar while downloading. Verifies each
    /// download against its published `.sha256` and installs into the
    /// user install directory (`~/.local/bin`, or
    /// `%LOCALAPPDATA%\pcms\bin` on Windows); the config file is
    /// never touched. A running server keeps the old version until
    /// `pcms restart`. No update button exists in the GUI on purpose.
    Update {
        /// Only check whether an update is available; do not download
        /// or install anything.
        #[arg(long, conflicts_with = "force")]
        check: bool,
        /// Reinstall even when the latest version is already installed.
        #[arg(long)]
        force: bool,
    },
    /// Print the Agent Skill for using pcms on this machine.
    Skills {
        /// Print the machine-readable Agent Skills bundle as JSON.
        #[arg(long, conflicts_with = "output")]
        json: bool,
        /// Write `pcms/SKILL.md` under this directory instead of
        /// printing it.
        #[arg(long, value_name = "DIRECTORY")]
        output: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub enum TunnelCommands {
    /// Enable the public tunnel: provision the stable public
    /// hostname if needed, set `[tunnel] enabled = true`, and print
    /// the public and MCP URLs. Anyone who knows the URL can reach
    /// this server; the bearer token is still required. Restart pcms
    /// afterwards if it is already running.
    Enable,
    /// Disable the public tunnel (`[tunnel] enabled = false`). The
    /// provisioned identity is kept, so re-enabling reuses the same
    /// public address. Restart pcms afterwards if it is running.
    Disable,
    /// Show tunnel state: enabled or disabled, the public and MCP
    /// URLs once provisioned, the relay API in effect, and whether
    /// the server is running.
    Status,
}

fn die(msg: &str) -> ExitCode {
    eprintln!("ERROR: {msg}");
    ExitCode::from(1)
}

/// Token check for the CLI (stricter than the server core): missing AND
/// placeholder are both refused, with hints pointing at the config file.
fn check_token(cfg: &Config) -> Result<(), ExitCode> {
    // Placeholder first: it is long enough to pass the length check,
    // so it needs its own message.
    if cfg.token == PLACEHOLDER_TOKEN {
        eprintln!(
            "ERROR: token in {} is still the placeholder. Generate a real one:\n   openssl rand -hex 32",
            cfg.config_path().display()
        );
        return Err(ExitCode::from(1));
    }
    if !config::token_acceptable(&cfg.token) {
        eprintln!(
            "ERROR: token in {} is missing or too short (minimum {} characters). Generate a real one:\n   openssl rand -hex 32",
            cfg.config_path().display(),
            config::MIN_TOKEN_LEN
        );
        return Err(ExitCode::from(1));
    }
    Ok(())
}

fn load_config() -> Result<Config, ExitCode> {
    config::load().map_err(|msg| {
        eprintln!("{msg}");
        ExitCode::from(1)
    })
}

/// Host to probe: `0.0.0.0`/`::`/`[::]`/empty map to `127.0.0.1` (you cannot
/// connect to `0.0.0.0` as a destination).
fn health_host(cfg: &Config) -> String {
    match cfg.host.as_str() {
        "" | "0.0.0.0" | "::" | "[::]" => "127.0.0.1".to_string(),
        other => other.to_string(),
    }
}

fn bracket(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn base_url(cfg: &Config) -> String {
    format!("http://{}:{}", bracket(&health_host(cfg)), cfg.port)
}

fn health_url(cfg: &Config) -> String {
    format!("{}/health", base_url(cfg))
}

fn run_log(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("run.log")
}

fn pid_file(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("run.pid")
}

fn server_log(cfg: &Config) -> PathBuf {
    cfg.log_file()
}

async fn health_ok(cfg: &Config) -> bool {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    match client.get(health_url(cfg)).send().await {
        Ok(r) => r.status().is_success(),
        Err(_) => false,
    }
}

/// True iff anything accepts a TCP connection on the health host:port
/// (0.5 s timeout).
fn port_in_use(cfg: &Config) -> bool {
    let host = health_host(cfg);
    let target = format!("{host}:{}", cfg.port);
    let addrs: Vec<SocketAddr> = match target.to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(_) => return false,
    };
    addrs
        .iter()
        .any(|addr| TcpStream::connect_timeout(addr, Duration::from_millis(500)).is_ok())
}

/// Absolute path of this `pcms` binary (canonicalised when possible).
fn own_binary_path() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| {
            let canon = fs::canonicalize(&p).unwrap_or(p);
            canon.to_string_lossy().into_owned()
        })
        .unwrap_or_default()
}

#[cfg(unix)]
fn pid_cmdline(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/cmdline")).ok()
}

#[cfg(unix)]
fn pid_comm(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
}

/// Normalise a Windows path for comparison: strip the `\\?\`
/// verbatim prefix `canonicalize` adds, unify separators, lowercase.
#[cfg_attr(not(windows), allow(dead_code))]
fn normalise_windows_path(path: &str) -> String {
    let stripped = path.strip_prefix(r"\\?\").unwrap_or(path);
    stripped.replace('/', "\\").to_ascii_lowercase()
}

/// Pure Windows identity check (unit-tested on every platform): the
/// process name is `pcms.exe`, its executable is this binary, its
/// argv contains the `serve` subcommand, and — when the working
/// directory is readable — it is this config's state dir (so a
/// server from another config home is never stopped by this one).
/// An unreadable cwd is accepted only on the strength of the
/// name+exe+argv checks; a mismatched cwd always refuses.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_process_is_ours(
    name: &str,
    exe: Option<&str>,
    argv: &[String],
    cwd: Option<&str>,
    binary_path: &str,
    state_dir: &Path,
) -> bool {
    if !name.eq_ignore_ascii_case("pcms.exe") && !name.eq_ignore_ascii_case("pcms") {
        return false;
    }
    if binary_path.is_empty() {
        return false;
    }
    match exe {
        Some(exe) if normalise_windows_path(exe) == normalise_windows_path(binary_path) => {}
        _ => return false,
    }
    if !argv.iter().any(|a| a == "serve") {
        return false;
    }
    if let Some(cwd) = cwd {
        if normalise_windows_path(cwd) != normalise_windows_path(&state_dir.to_string_lossy()) {
            return false;
        }
    }
    true
}

/// Snapshot of one process via sysinfo: (name, exe, argv, cwd).
#[cfg(windows)]
type ProcessSnapshot = (String, Option<String>, Vec<String>, Option<String>);

#[cfg(windows)]
fn sysinfo_process(pid: u32) -> Option<ProcessSnapshot> {
    use sysinfo::{Pid, System};
    let mut sys = System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let proc_ = sys.process(Pid::from_u32(pid))?;
    Some((
        proc_.name().to_string_lossy().into_owned(),
        proc_.exe().map(|p| p.to_string_lossy().into_owned()),
        proc_
            .cmd()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        proc_.cwd().map(|p| p.to_string_lossy().into_owned()),
    ))
}

/// A PID is "ours" only if ALL hold: alive, `comm` is `pcms`, the
/// cmdline mentions this `pcms` binary path, and (on Unix) the
/// process's working directory is the state dir. The `comm` check exists so a
/// shell or editor whose cmdline merely mentions the binary is never
/// killed; the cwd check exists so a server from another config home is never
/// stopped by this home's `stop`. Windows uses the sysinfo equivalent
/// ([`windows_process_is_ours`]: name `pcms.exe`, exe is this binary,
/// argv contains `serve`, cwd is the state dir when readable).
fn is_our_pid(pid: u32, binary_path: &str, state_dir: &std::path::Path) -> bool {
    // Never match our own CLI process: the CLI binary is `pcms`, its
    // comm is `pcms`, and its cmdline contains its own path — without this
    // exclusion every invocation would find itself as "already running",
    // and `stop` would signal its own process group.
    if pid == 0 || pid == std::process::id() || !pid_is_alive(pid) {
        return false;
    }
    #[cfg(windows)]
    {
        // The cfg'd blocks below make this the tail on Windows only.
        #[allow(clippy::needless_return)]
        return match sysinfo_process(pid) {
            Some((name, exe, argv, cwd)) => windows_process_is_ours(
                &name,
                exe.as_deref(),
                &argv,
                cwd.as_deref(),
                binary_path,
                state_dir,
            ),
            None => false,
        };
    }
    #[cfg(unix)]
    {
        let want = fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
        match fs::read_link(format!("/proc/{pid}/cwd")) {
            Ok(cwd) if cwd == want => {}
            _ => return false,
        }
        if pid_comm(pid).as_deref() != Some("pcms") {
            return false;
        }
        match pid_cmdline(pid) {
            Some(cmdline) => !binary_path.is_empty() && cmdline.contains(binary_path),
            None => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (binary_path, state_dir);
        false
    }
}

fn read_pid_file(cfg: &Config) -> Option<u32> {
    fs::read_to_string(pid_file(cfg))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
}

/// The PID-file PID (if it passes `is_our_pid`) plus every PID whose
/// cmdline points at this binary and passes `is_our_pid`, deduplicated,
/// PID-file PID first. Always succeeds.
fn find_server_pids(cfg: &Config) -> Vec<u32> {
    let binary_path = own_binary_path();
    let mut out: Vec<u32> = Vec::new();
    if let Some(pid) = read_pid_file(cfg) {
        if is_our_pid(pid, &binary_path, &cfg.state_dir) {
            out.push(pid);
        }
    }
    #[cfg(unix)]
    {
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                if let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() {
                    if !out.contains(&pid) && is_our_pid(pid, &binary_path, &cfg.state_dir) {
                        out.push(pid);
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    {
        // One sysinfo snapshot for the scan; each candidate is then
        // verified by the same pure identity check (name + exe +
        // `serve` argv + state-dir cwd when readable).
        use sysinfo::System;
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        for (pid, proc_) in sys.processes() {
            let pid = pid.as_u32();
            if out.contains(&pid) || pid == std::process::id() {
                continue;
            }
            let name = proc_.name().to_string_lossy().into_owned();
            let exe = proc_.exe().map(|p| p.to_string_lossy().into_owned());
            let argv: Vec<String> = proc_
                .cmd()
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let cwd = proc_.cwd().map(|p| p.to_string_lossy().into_owned());
            if windows_process_is_ours(
                &name,
                exe.as_deref(),
                &argv,
                cwd.as_deref(),
                &binary_path,
                &cfg.state_dir,
            ) {
                out.push(pid);
            }
        }
    }
    out
}

fn remove_pid_file(cfg: &Config) {
    let _ = fs::remove_file(pid_file(cfg));
}

/// Last `n` lines of a (possibly huge) log file, read by seeking
/// backwards from the end in 8 KiB chunks — never the whole file.
/// The backward scan is capped at 16 MiB; a single line longer than
/// that is returned truncated to its tail. Missing/unreadable file
/// or `n == 0` yields no lines.
fn last_lines(path: &PathBuf, n: usize) -> Vec<String> {
    const CHUNK: u64 = 8 * 1024;
    const MAX_SCAN: u64 = 16 * 1024 * 1024;
    if n == 0 {
        return Vec::new();
    }
    let Ok(mut f) = fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return Vec::new();
    };
    let mut buf: Vec<u8> = Vec::new();
    let mut pos = len;
    // Stop once we hold more than n newlines (the first line in the
    // buffer is then certainly complete) or hit the scan cap / BOF.
    while pos > 0 && (buf.len() as u64) < MAX_SCAN {
        if buf.iter().filter(|b| **b == b'\n').count() > n {
            break;
        }
        let step = CHUNK.min(pos);
        pos -= step;
        if f.seek(SeekFrom::Start(pos)).is_err() {
            return Vec::new();
        }
        let mut chunk = vec![0u8; step as usize];
        if f.read_exact(&mut chunk).is_err() {
            return Vec::new();
        }
        chunk.extend_from_slice(&buf);
        buf = chunk;
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].to_vec()
}

/// One bounded follow-read for `pcms logs`: at most `cap` bytes from
/// `offset`. If the file shrank below `offset` (rotated/truncated),
/// restart from the beginning. Returns the bytes read (possibly
/// empty); `offset` is advanced past them.
fn read_follow_chunk(path: &Path, offset: &mut u64, cap: u64) -> Vec<u8> {
    let Ok(mut f) = fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len < *offset {
        *offset = 0;
    }
    if f.seek(SeekFrom::Start(*offset)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.take(cap).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    *offset += buf.len() as u64;
    buf
}

/// Create the config file with a fresh random token. Refuses to
/// overwrite an existing file. The token is never printed.
fn cmd_init() -> ExitCode {
    let path = match config::config_path() {
        Ok(p) => p,
        Err(msg) => return die(&msg),
    };
    if path.exists() {
        eprintln!("ERROR: config file already exists: {}", path.display());
        eprintln!("Edit it directly, or remove it and run `pcms init` again to start fresh.");
        return ExitCode::from(1);
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    if let Err(e) = fs::create_dir_all(dir) {
        return die(&format!("cannot create {}: {e}", dir.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let token = config::generate_token();
    let content = config::default_conf_toml(&token);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(content.as_bytes()) {
                    return die(&format!("cannot write {}: {e}", path.display()));
                }
            }
            Err(e) => return die(&format!("cannot write {}: {e}", path.display())),
        }
    }
    #[cfg(not(unix))]
    {
        // create_new (never truncate a pre-planted file), then a
        // best-effort owner-only DACL on Windows.
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(content.as_bytes()) {
                    return die(&format!("cannot write {}: {e}", path.display()));
                }
                drop(f);
                config::restrict_file_owner_only(&path);
            }
            Err(e) => return die(&format!("cannot write {}: {e}", path.display())),
        }
    }
    println!("Wrote config file: {}", path.display());
    println!("Next: edit it if you need a different host or port, then run `pcms start`.");
    println!("The token is inside the file (readable only by you) — keep it secret.");
    ExitCode::SUCCESS
}

/// Message for the B5 state: a server answers `/health` at `url`, but
/// no PID passes the ownership guard for this config/state home (no
/// pid file, or the pid file names an unverified PID). Pure so the
/// wording is unit-tested; `action` is `stop` or `restart`. Identity
/// safety first: pcms never kills by port, so both commands refuse
/// (exit 1) instead of claiming success.
fn unidentified_server_message(
    action: &str,
    url: &str,
    config_path: &Path,
    state_dir: &Path,
    pid_file: &Path,
    pid_file_pid: Option<u32>,
) -> String {
    let pid_note = match pid_file_pid {
        Some(pid) => format!(
            "pid file {} names pid {pid}, which is not verified as this CLI's server",
            pid_file.display()
        ),
        None => format!("no pid file at {}", pid_file.display()),
    };
    let mut msg = format!(
        "ERROR: a pcms server is responding at {url}, but this CLI cannot identify it as its own server ({pid_note}), so `pcms {action}` will not stop it.\n  config: {}\n  state dir: {}\n  pcms will not kill a process it cannot identify (it does not kill by port).\n  Stop it from where it was started (the terminal or service that launched it), or re-run with the same XDG_CONFIG_HOME/XDG_STATE_HOME (Windows: %APPDATA%/%LOCALAPPDATA%) it was started with so this CLI finds its pid file, then retry.",
        config_path.display(),
        state_dir.display()
    );
    if action == "restart" {
        msg.push_str("\n  No second instance was started.");
    }
    msg
}

fn unidentified_server_error(action: &str, cfg: &Config) -> String {
    unidentified_server_message(
        action,
        &base_url(cfg),
        &cfg.config_path(),
        &cfg.state_dir,
        &pid_file(cfg),
        read_pid_file(cfg),
    )
}

async fn cmd_start(cfg: &Config) -> ExitCode {
    if let Err(code) = check_token(cfg) {
        return code;
    }
    let url = base_url(cfg);
    let pids = find_server_pids(cfg);
    if let Some(first) = pids.first() {
        if health_ok(cfg).await {
            println!("pcms is already running (pid {first}) at {url}");
            println!("  logs:    pcms logs");
            println!("  stop:    pcms stop");
            return ExitCode::SUCCESS;
        }
        return die(&format!(
            "pid {first} looks like this server but /health is not responding; run pcms stop first"
        ));
    }
    if health_ok(cfg).await {
        println!("A pcms server is already responding at {url}");
        println!("It was not started by this CLI for this config/state home, so `pcms stop`/`pcms restart` will refuse to stop it.");
        println!("  config: {}", cfg.config_path().display());
        println!("  state dir: {}", cfg.state_dir.display());
        return ExitCode::SUCCESS;
    }
    if port_in_use(cfg) {
        return die(&format!(
            "port {} is already in use by another program (see `port` in {})",
            cfg.port,
            cfg.config_path().display()
        ));
    }
    if let Err(e) = fs::create_dir_all(&cfg.state_dir) {
        return die(&format!(
            "cannot create state dir {}: {e}",
            cfg.state_dir.display()
        ));
    }
    remove_pid_file(cfg);
    // run.log is the detached child's stdout/stderr fd: it cannot be
    // rotated mid-run (the fd follows the inode), so the bound is
    // enforced here at start — rotate instead of truncating when it
    // grew past the log cap, otherwise append to the previous run's
    // log. (server.log, the application log, rotates by size while
    // running via logging::SizeRotatingWriter.)
    let run = run_log(cfg);
    if fs::metadata(&run).map(|m| m.len()).unwrap_or(0) > crate::logging::MAX_LOG_BYTES {
        crate::logging::rotate_file(&run);
    }
    println!("Starting pcms ...");

    // Detached launch: own process group (setsid-equivalent for group-kill
    // purposes; DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP on Windows),
    // stdin null, stdout+stderr appended to run.log.
    // The child runs with cwd = the state dir (which is also what the
    // PID-ownership guard checks) and resolves the same config path
    // from the platform dirs — no variables are set for it.
    let log_file = match fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(run_log(cfg))
    {
        Ok(f) => f,
        Err(e) => return die(&format!("cannot open run log: {e}")),
    };
    let log_file2 = match log_file.try_clone() {
        Ok(f) => f,
        Err(e) => return die(&format!("cannot open run log: {e}")),
    };
    #[cfg(unix)]
    let child = {
        use std::os::unix::process::CommandExt;
        std::process::Command::new(
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("pcms")),
        )
        .arg("serve")
        .current_dir(&cfg.state_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log_file))
        .stderr(std::process::Stdio::from(log_file2))
        .process_group(0)
        .spawn()
    };
    #[cfg(windows)]
    let child = {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS (0x8): no console, survives the parent
        // terminal closing. CREATE_NEW_PROCESS_GROUP (0x200): its own
        // group, so Ctrl-C in the parent's console cannot reach it.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        std::process::Command::new(
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("pcms")),
        )
        .arg("serve")
        .current_dir(&cfg.state_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(log_file))
        .stderr(std::process::Stdio::from(log_file2))
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
    };
    #[cfg(not(any(unix, windows)))]
    let child = std::process::Command::new(
        std::env::current_exe().unwrap_or_else(|_| PathBuf::from("pcms")),
    )
    .arg("serve")
    .current_dir(&cfg.state_dir)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::from(log_file))
    .stderr(std::process::Stdio::from(log_file2))
    .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return die(&format!("failed to start server: {e}")),
    };
    let pid = child.id();
    if fs::write(pid_file(cfg), pid.to_string()).is_err() {
        return die("cannot write pid file");
    }

    // Health poll (~20 s): up to 80 x (probe + 0.25 s); a fast crash is
    // noticed immediately via the PID check.
    let mut up = false;
    for _ in 0..80 {
        if !pid_is_alive(pid) {
            break;
        }
        if health_ok(cfg).await {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if up {
        println!("pcms is running (pid {pid}) at {url}");
        println!("  logs:    pcms logs");
        println!("  status:  pcms status");
        println!("  stop:    pcms stop");
        println!();
        println!("This is not installed as a service: closing the session/rebooting stops it.");
        return ExitCode::SUCCESS;
    }
    eprintln!("ERROR: server did not come up.");
    let tail = last_lines(&run_log(cfg), 20);
    if !tail.is_empty() {
        eprintln!("--- last lines of {} ---", run_log(cfg).display());
        for line in tail {
            eprintln!("{line}");
        }
    }
    if pid_is_alive(pid) {
        #[cfg(unix)]
        {
            // Process-group first, falling back to the bare PID.
            if unsafe { libc::kill(-(pid as i32), libc::SIGTERM) } != 0 {
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            }
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
    remove_pid_file(cfg);
    ExitCode::from(1)
}

/// One-line tunnel summary for `pcms status`, or `None` when the
/// tunnel is disabled (the common case stays quiet).
fn tunnel_status_line(cfg: &Config) -> Option<String> {
    if !cfg.tunnel.enabled {
        return None;
    }
    let info = crate::tunnel::info(cfg);
    Some(match &info.mcp_url {
        Some(mcp_url) => format!("tunnel: enabled, public MCP URL {mcp_url}"),
        None => "tunnel: enabled, not provisioned yet (see `pcms tunnel status`)".to_string(),
    })
}

async fn cmd_status(cfg: &Config) -> ExitCode {
    let url = base_url(cfg);
    // Safety posture from the loaded config, on every branch.
    let posture = crate::safety::posture_summary(cfg);
    let tunnel_line = tunnel_status_line(cfg);
    if let Some(pid) = read_pid_file(cfg) {
        if is_our_pid(pid, &own_binary_path(), &cfg.state_dir) {
            if health_ok(cfg).await {
                println!("pcms is running (pid {pid}) at {url}");
                println!("  {posture}");
                if let Some(line) = &tunnel_line {
                    println!("  {line}");
                }
                return ExitCode::SUCCESS;
            }
            println!("pcms process {pid} exists but /health is not responding");
            println!("  log: {}", run_log(cfg).display());
            println!("  {posture}");
            if let Some(line) = &tunnel_line {
                println!("  {line}");
            }
            return ExitCode::from(1);
        }
    }
    if health_ok(cfg).await {
        // Responding but not ours: keep any pid file for diagnosis.
        println!("A pcms server is responding at {url} (not started by this CLI)");
        println!("  {posture}");
        if let Some(line) = &tunnel_line {
            println!("  {line}");
        }
        println!(
            "  note: posture is from this config file; the responding server was not started by this CLI and may use different settings"
        );
        println!("  config: {}", cfg.config_path().display());
        println!("  state dir: {}", cfg.state_dir.display());
        println!("  pid file: {}", pid_file(cfg).display());
        return ExitCode::SUCCESS;
    }
    remove_pid_file(cfg);
    println!("pcms is stopped");
    println!("  {posture}");
    if let Some(line) = &tunnel_line {
        println!("  {line}");
    }
    ExitCode::from(3)
}

async fn cmd_tunnel_enable(cfg: &Config) -> ExitCode {
    if let Err(code) = check_token(cfg) {
        return code;
    }
    // Provision first: if the relay is unreachable nothing in the
    // config changes, and re-running resumes provisioning.
    println!("Provisioning public tunnel (first run creates the stable hostname)...");
    let hostname = match crate::tunnel::ensure_identity(cfg).await {
        Ok(hostname) => hostname,
        Err(message) => return die(&message),
    };
    if let Err(message) = config::set_tunnel_enabled_in_file(&cfg.config_path(), true) {
        return die(&message);
    }
    println!("Public tunnel enabled.");
    println!("  public URL: https://{hostname}");
    println!("  MCP URL:    https://{hostname}/mcp");
    println!("Anyone who knows this URL can reach pcms; the bearer token is still required.");
    if health_ok(cfg).await {
        println!("pcms is already running: restart it to apply (`pcms restart`).");
    } else {
        println!("Start pcms to publish it (`pcms start`).");
    }
    ExitCode::SUCCESS
}

async fn cmd_tunnel_disable(cfg: &Config) -> ExitCode {
    if let Err(message) = config::set_tunnel_enabled_in_file(&cfg.config_path(), false) {
        return die(&message);
    }
    println!("Public tunnel disabled.");
    if let Some(mcp_url) = crate::tunnel::info(cfg).mcp_url {
        println!("  address kept for re-enable: {mcp_url}");
    }
    if health_ok(cfg).await {
        println!("pcms is running: restart it to apply (`pcms restart`).");
    }
    ExitCode::SUCCESS
}

async fn cmd_tunnel_status(cfg: &Config) -> ExitCode {
    let info = crate::tunnel::info(cfg);
    println!(
        "tunnel: {}",
        if info.enabled { "enabled" } else { "disabled" }
    );
    match (&info.public_url, &info.mcp_url) {
        (Some(public_url), Some(mcp_url)) => {
            println!("  public URL: {public_url}");
            println!("  MCP URL:    {mcp_url}");
        }
        _ => println!("  public URL: not provisioned yet (run `pcms tunnel enable`)"),
    }
    println!(
        "  relay API:  {}{}",
        info.api_url,
        if info.api_is_default {
            " (hosted default)"
        } else {
            " (self-hosted)"
        }
    );
    println!(
        "  server:     {}",
        if health_ok(cfg).await {
            "running"
        } else {
            "not running"
        }
    );
    ExitCode::SUCCESS
}

async fn cmd_logs(cfg: &Config) -> ExitCode {
    let run = run_log(cfg);
    let app = server_log(cfg);
    let run_exists = run.exists();
    let app_exists = app.exists();
    if !run_exists && !app_exists {
        println!("No logs yet. Start the server with pcms start");
        return ExitCode::from(1);
    }
    let mut offsets: Vec<(PathBuf, u64)> = Vec::new();
    // Print via fallible writes: piping to `head` (or any closed stdout)
    // must exit quietly, not panic on EPIPE the way `println!` does.
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for (path, exists) in [(&run, run_exists), (&app, app_exists)] {
        if !exists {
            continue;
        }
        if run_exists && app_exists && writeln!(out, "==> {} <==", path.display()).is_err() {
            return ExitCode::SUCCESS;
        }
        for line in last_lines(path, 100) {
            if writeln!(out, "{line}").is_err() {
                return ExitCode::SUCCESS;
            }
        }
        let len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        offsets.push((path.clone(), len));
    }
    // Follow new output until Ctrl-C (tail -f equivalent).
    if writeln!(out, "-- following (Ctrl-C to stop) --").is_err() {
        return ExitCode::SUCCESS;
    }
    let _ = out.flush();
    drop(out);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {
                let stdout = std::io::stdout();
                let mut out = stdout.lock();
                for (path, offset) in offsets.iter_mut() {
                    // Bounded chunk per poll; a file that shrank
                    // (rotated/truncated) restarts from offset 0.
                    let buf = read_follow_chunk(path, offset, 64 * 1024);
                    if !buf.is_empty() {
                        if out.write_all(&buf).is_err() {
                            return ExitCode::SUCCESS;
                        }
                        let _ = out.flush();
                    }
                }
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(unix)]
fn signal_pid(pid: u32, sig: libc::c_int) {
    // Process group first, falling back to the bare PID.
    if unsafe { libc::kill(-(pid as i32), sig) } != 0 {
        unsafe { libc::kill(pid as i32, sig) };
    }
}

/// `taskkill` argv for terminating a verified server PID tree:
/// graceful (`/T` only) or forced (`/T /F`). Pure builder — the PID
/// is a number, never shell-interpolated.
#[cfg_attr(not(windows), allow(dead_code))]
fn taskkill_args(pid: u32, force: bool) -> Vec<String> {
    let mut args = vec!["/PID".to_string(), pid.to_string(), "/T".to_string()];
    if force {
        args.push("/F".to_string());
    }
    args
}

async fn cmd_stop(cfg: &Config) -> ExitCode {
    let pids = find_server_pids(cfg);
    if pids.is_empty() {
        if health_ok(cfg).await {
            // Responding but unidentified: refusing is the only safe
            // answer -- never kill by port, never claim "already
            // stopped" while a server is answering.
            eprintln!("{}", unidentified_server_error("stop", cfg));
            return ExitCode::from(1);
        }
        remove_pid_file(cfg);
        println!("pcms is already stopped");
        return ExitCode::SUCCESS;
    }
    let joined = pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    println!("Stopping pcms (pid {joined}) ...");
    #[cfg(unix)]
    for pid in &pids {
        signal_pid(*pid, libc::SIGTERM);
    }
    #[cfg(windows)]
    for pid in &pids {
        // Re-verify identity immediately before terminating: the PID
        // list was built moments ago, but a reused PID must never be
        // killed. Graceful tree termination first (no /F).
        if is_our_pid(*pid, &own_binary_path(), &cfg.state_dir) {
            let _ = std::process::Command::new("taskkill")
                .args(taskkill_args(*pid, false))
                .output();
        }
    }
    // Grace period, up to 10 s.
    for _ in 0..100 {
        if pids.iter().all(|pid| !pid_is_alive(*pid)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // SIGKILL stragglers; no wait after SIGKILL.
    #[cfg(unix)]
    for pid in &pids {
        if pid_is_alive(*pid) {
            eprintln!("Process {pid} ignored SIGTERM; sending SIGKILL");
            signal_pid(*pid, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    for pid in &pids {
        if pid_is_alive(*pid) && is_our_pid(*pid, &own_binary_path(), &cfg.state_dir) {
            eprintln!("Process {pid} did not exit; forcing termination");
            let _ = std::process::Command::new("taskkill")
                .args(taskkill_args(*pid, true))
                .output();
        }
    }
    remove_pid_file(cfg);
    println!("pcms stopped");
    ExitCode::SUCCESS
}

/// `pcms restart`: stop, then start -- except in the unidentified-
/// responding state, where it refuses up front (exit 1) instead of
/// printing "already stopped" and then failing/confusingly succeeding
/// against the still-running server. No second instance is started.
async fn cmd_restart(cfg: &Config) -> ExitCode {
    if find_server_pids(cfg).is_empty() && health_ok(cfg).await {
        eprintln!("{}", unidentified_server_error("restart", cfg));
        return ExitCode::from(1);
    }
    let _ = cmd_stop(cfg).await;
    cmd_start(cfg).await
}

/// Signal ONE process by PID (never the process group): rotation's
/// SIGHUP must reach only the server, never its group. `signal_pid`
/// above kills the whole group on purpose (stop); it must NOT be
/// reused here.
#[cfg(unix)]
fn signal_single_pid(pid: u32, sig: libc::c_int) -> bool {
    unsafe { libc::kill(pid as i32, sig) == 0 }
}

/// Send SIGHUP to each running server PID (single-PID signal, never
/// the process group) so it reloads the token from the config file.
/// Returns true if at least one server was signalled. On a platform
/// with no SIGHUP there is nothing to signal.
#[cfg(unix)]
fn sighup_server_pids(pids: &[u32]) -> bool {
    let mut signalled = false;
    for pid in pids {
        if signal_single_pid(*pid, libc::SIGHUP) {
            signalled = true;
            println!("Signalled server (pid {pid}) to reload the token.");
        } else {
            eprintln!(
                "WARNING: could not signal server (pid {pid}); it may still use the old token."
            );
        }
    }
    signalled
}

#[cfg(not(unix))]
fn sighup_server_pids(_pids: &[u32]) -> bool {
    false
}

/// POST a `tools/list` request with `token` (if `Some`) and return the
/// HTTP status, or `None` if the request could not be made at all.
/// Used by rotation verification only — the token is never logged.
async fn tools_list_status(cfg: &Config, token: Option<&str>) -> Option<reqwest::StatusCode> {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => return None,
    };
    let mut req = client
        .post(format!("{}/mcp", base_url(cfg)))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {},
        }));
    if let Some(t) = token {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    match req.send().await {
        Ok(r) => Some(r.status()),
        Err(_) => None,
    }
}

/// Rotate the bearer token: fresh token in `conf.toml` (in place),
/// SIGHUP a running server so it switches with no restart, and verify
/// from inside the command that the new token works and the old one is
/// rejected (401). The new token is printed exactly once, here, with
/// a save-it-now note — and nowhere else (never to a log file).
async fn cmd_rotate_token(cfg: &Config) -> ExitCode {
    let old_token = cfg.token.clone();
    let new_token = config::generate_token();
    let path = cfg.config_path();
    if let Err(msg) = config::rotate_token_in_file(&path, &new_token) {
        eprintln!("{msg}");
        return ExitCode::from(1);
    }
    println!("Token updated in {}", path.display());
    // A running server (started by `pcms start` or by the systemd user
    // service) picks the new token up via SIGHUP — no restart, no
    // dropped registry or in-flight work.
    let pids = find_server_pids(cfg);
    let signalled = sighup_server_pids(&pids);
    println!();
    println!("New token: {new_token}");
    println!(
        "Save it now — this is the only time it is shown. It is stored in {} (0600).",
        path.display()
    );
    if pids.is_empty() {
        if health_ok(cfg).await {
            println!(
                "No server process was found, but something is responding at {}; restart it to pick up the new token.",
                base_url(cfg)
            );
        } else {
            println!("No server is running; the new token takes effect on the next start.");
        }
        return ExitCode::SUCCESS;
    }
    if !signalled {
        eprintln!(
            "ERROR: could not signal the running server; the new token is in the config file but the server may still use the old token. Restart it with `pcms restart`."
        );
        return ExitCode::from(1);
    }
    // Verify from inside the command: the new token must work and the
    // old token must be rejected (401). Poll briefly: the SIGHUP
    // reload is fast on Unix, but on platforms without SIGHUP the
    // server notices the changed file via its ~2 s config watch, so
    // the check retries instead of failing instantly.
    let mut verified = false;
    for _ in 0..20 {
        let new_ok =
            tools_list_status(cfg, Some(&new_token)).await == Some(reqwest::StatusCode::OK);
        let old_dead = if old_token.is_empty() {
            true
        } else {
            tools_list_status(cfg, Some(&old_token)).await
                == Some(reqwest::StatusCode::UNAUTHORIZED)
        };
        if new_ok && old_dead {
            verified = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if verified {
        println!("Verified: the new token works and the old token is rejected (401).");
        ExitCode::SUCCESS
    } else {
        eprintln!(
            "ERROR: the server did not pick up the new token (new token not accepted, or old token still accepted). The new token above is in the config file; restart the server with `pcms restart` and check the logs."
        );
        ExitCode::from(1)
    }
}

/// The foreground server (what `start` spawns detached). Token check here
/// is the CLI's strict one (missing AND placeholder).
async fn cmd_serve(cfg: Config) -> ExitCode {
    #[cfg(windows)]
    {
        // Per-monitor DPI awareness v2, falling back to v1, ignoring
        // failure.
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, PROCESS_PER_MONITOR_DPI_AWARE,
        };
        unsafe {
            if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
                let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
            }
        }
    }
    if let Err(code) = check_token(&cfg) {
        return code;
    }
    if let Err(e) = fs::create_dir_all(&cfg.state_dir) {
        eprintln!(
            "ERROR: cannot create state dir {}: {e}",
            cfg.state_dir.display()
        );
        return ExitCode::from(1);
    }
    crate::logging::init(&cfg.log_file());
    let redactor = Arc::new(Redactor::new(
        &cfg.home_dir.to_string_lossy(),
        &cfg.state_dir.to_string_lossy(),
        &cfg.token,
    ));
    let cfg = Arc::new(cfg);
    let state = AppState::new(cfg, redactor);
    let dropped = {
        let mut reg = state.registry.lock().await;
        reg.gc_dead()
    };
    if !dropped.is_empty() {
        tracing::info!("GC dropped {} dead process entries", dropped.len());
    }
    match serve_server(state).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::from(1)
        }
    }
}

/// Task Scheduler task name for `pcms enable` on Windows.
#[cfg_attr(not(windows), allow(dead_code))]
const WINDOWS_TASK_NAME: &str = "pcms";

/// Escape a string for XML element text.
#[cfg_attr(not(windows), allow(dead_code))]
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The Task Scheduler XML `pcms enable` registers on Windows: a
/// logon trigger running `<exe> serve` with cwd = the state dir
/// (what the PID-ownership guard checks), least privilege, no
/// execution time limit, and restart-on-failure (Task Scheduler's
/// minimum interval is 1 minute; count is capped at 999) — the
/// closest equivalent of the systemd unit's `Restart=on-failure`.
/// Pure builder so the XML (and its escaping) is unit-tested on
/// every platform; registration itself is Windows-only.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_task_xml(exe: &str, state_dir: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
         <Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
         <RegistrationInfo><Description>pcms server</Description></RegistrationInfo>\n\
         <Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers>\n\
         <Principals><Principal id=\"Author\"><LogonType>InteractiveToken</LogonType>\
         <RunLevel>LeastPrivilege</RunLevel></Principal></Principals>\n\
         <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\
         <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\
         <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\
         <AllowHardTerminate>true</AllowHardTerminate>\
         <StartWhenAvailable>true</StartWhenAvailable>\
         <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\
         <AllowStartOnDemand>true</AllowStartOnDemand><Enabled>true</Enabled>\
         <Hidden>false</Hidden><RunOnlyIfIdle>false</RunOnlyIfIdle>\
         <WakeToRun>false</WakeToRun><ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\
         <Priority>7</Priority>\
         <RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure>\
         </Settings>\n\
         <Actions Context=\"Author\"><Exec><Command>{}</Command>\
         <Arguments>serve</Arguments><WorkingDirectory>{}</WorkingDirectory>\
         </Exec></Actions>\n</Task>\n",
        xml_escape(exe),
        xml_escape(&state_dir.to_string_lossy())
    )
}

/// Encode task XML the way `schtasks /Create /XML` expects it:
/// UTF-16LE with a byte-order mark.
#[cfg_attr(not(windows), allow(dead_code))]
fn utf16le_bom(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// `schtasks.exe` argv builders (pure; always exec'd directly, never
/// through a shell, so paths with spaces need no quoting games).
#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_create_args(xml_path: &Path) -> Vec<String> {
    vec![
        "/Create".into(),
        "/TN".into(),
        WINDOWS_TASK_NAME.into(),
        "/XML".into(),
        xml_path.to_string_lossy().into_owned(),
        "/F".into(),
    ]
}

#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_run_args() -> Vec<String> {
    vec!["/Run".into(), "/TN".into(), WINDOWS_TASK_NAME.into()]
}

#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_end_args() -> Vec<String> {
    vec!["/End".into(), "/TN".into(), WINDOWS_TASK_NAME.into()]
}

#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_delete_args() -> Vec<String> {
    vec![
        "/Delete".into(),
        "/TN".into(),
        WINDOWS_TASK_NAME.into(),
        "/F".into(),
    ]
}

#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_query_args() -> Vec<String> {
    vec!["/Query".into(), "/TN".into(), WINDOWS_TASK_NAME.into()]
}

/// Guidance for a failed `schtasks /Create` during Windows
/// `pcms enable` (pure, cfg-independent, unit-tested on Linux; the
/// registration itself is Windows-only and unverified here).
/// `existing_task` is the pre-create `/Query` result: `Some(true)` a
/// task with this name already exists, `Some(false)` none does,
/// `None` the query itself could not run.
#[cfg_attr(not(windows), allow(dead_code))]
fn schtasks_create_failure_guidance(
    task_name: &str,
    stdout: &str,
    stderr: &str,
    existing_task: Option<bool>,
) -> String {
    let mut msg = format!("ERROR: schtasks /Create /TN {task_name} failed:");
    for part in [stderr.trim(), stdout.trim()] {
        if !part.is_empty() {
            msg.push_str(&format!("\n{part}"));
        }
    }
    match existing_task {
        Some(true) => msg.push_str(&format!(
            "\nA Task Scheduler task named {task_name} already exists (schtasks /Query /TN {task_name} succeeded); it may be protected or owned by another account."
        )),
        Some(false) => msg.push_str(&format!(
            "\nNo existing Task Scheduler task named {task_name} was found (schtasks /Query /TN {task_name} found none)."
        )),
        None => msg.push_str(&format!(
            "\nCould not query for an existing task (schtasks /Query /TN {task_name} could not run)."
        )),
    }
    msg.push_str(&format!(
        "\nNo login service was installed. \"Access is denied\" usually means this terminal is not elevated, or Task Scheduler policy restricts creating logon tasks. To fix:\n  1. Open a terminal with Run as administrator, then re-run `pcms enable` (add `--now` to also start it).\n  2. Check the existing task with: schtasks /Query /TN {task_name}\n  3. If it still fails elevated, check Task Scheduler policy restrictions with your administrator."
    ));
    msg
}

#[cfg(windows)]
fn schtasks(args: &[String]) -> std::io::Result<std::process::Output> {
    std::process::Command::new("schtasks.exe")
        .args(args)
        .output()
}

/// Windows `pcms enable`: register the logon task from generated XML
/// (restart-on-failure needs XML; the `/SC ONLOGON` flag form cannot
/// express it). The XML file lives briefly in the state dir and is
/// removed after registration either way.
#[cfg(windows)]
fn cmd_enable_windows(cfg: &Config, now: bool) -> ExitCode {
    if let Err(e) = fs::create_dir_all(&cfg.state_dir) {
        return die(&format!(
            "cannot create state dir {}: {e}",
            cfg.state_dir.display()
        ));
    }
    // Query first so a /Create failure can say whether a (possibly
    // protected) task already exists; read-only and safe either way.
    let existing_task = match schtasks(&schtasks_query_args()) {
        Ok(out) => Some(out.status.success()),
        Err(_) => None,
    };
    let binary = own_binary_path();
    let xml_path = cfg.state_dir.join("pcms-task.xml");
    let xml = windows_task_xml(&binary, &cfg.state_dir);
    if let Err(e) = fs::write(&xml_path, utf16le_bom(&xml)) {
        return die(&format!("cannot write {}: {e}", xml_path.display()));
    }
    let created = schtasks(&schtasks_create_args(&xml_path));
    let _ = fs::remove_file(&xml_path);
    match created {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            eprintln!(
                "{}",
                schtasks_create_failure_guidance(
                    WINDOWS_TASK_NAME,
                    &String::from_utf8_lossy(&out.stdout),
                    &String::from_utf8_lossy(&out.stderr),
                    existing_task,
                )
            );
            return ExitCode::from(1);
        }
        Err(e) => return die(&format!("cannot run schtasks.exe: {e}")),
    }
    println!("Created Task Scheduler logon task: {WINDOWS_TASK_NAME}");
    if now {
        match schtasks(&schtasks_run_args()) {
            Ok(out) if out.status.success() => println!("Started pcms service."),
            Ok(out) => {
                eprintln!("ERROR: schtasks /Run /TN {WINDOWS_TASK_NAME} failed:");
                eprintln!("{}", String::from_utf8_lossy(&out.stderr));
                eprintln!("{}", String::from_utf8_lossy(&out.stdout));
                eprintln!("The logon task {WINDOWS_TASK_NAME} was created but not started. Try `schtasks /Run /TN {WINDOWS_TASK_NAME}` from an elevated terminal (Run as administrator), or start pcms with `pcms start`.");
                return ExitCode::from(1);
            }
            Err(e) => return die(&format!("cannot run schtasks.exe: {e}")),
        }
    }
    println!("Enabled pcms service (Task Scheduler task: {WINDOWS_TASK_NAME}).");
    ExitCode::SUCCESS
}

/// Windows `pcms disable`: end the task (tolerating not-running /
/// not-registered), then delete it (tolerating not-registered,
/// verified by a query so a real delete failure still errors).
#[cfg(windows)]
fn cmd_disable_windows() -> ExitCode {
    match schtasks(&schtasks_end_args()) {
        Ok(out) if out.status.success() => println!("Stopped pcms service."),
        Ok(_) => println!("pcms service was not running."),
        Err(e) => {
            eprintln!("ERROR: cannot run schtasks.exe: {e}");
            return ExitCode::from(1);
        }
    }
    match schtasks(&schtasks_delete_args()) {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            // Tolerate "task does not exist": if a query also fails,
            // there is nothing registered and disable has succeeded.
            let absent = matches!(schtasks(&schtasks_query_args()), Ok(q) if !q.status.success());
            if !absent {
                eprintln!("ERROR: schtasks /Delete /TN {WINDOWS_TASK_NAME} failed:");
                eprintln!("{}", String::from_utf8_lossy(&out.stderr));
                return ExitCode::from(1);
            }
        }
        Err(e) => return die(&format!("cannot run schtasks.exe: {e}")),
    }
    println!("Disabled pcms service. The Task Scheduler task was deleted.");
    ExitCode::SUCCESS
}

#[cfg(not(windows))]
fn systemctl(args: &[&str]) -> std::io::Result<std::process::Output> {
    std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
}

/// Directory for systemd user units: `$XDG_CONFIG_HOME/systemd/user`
/// (else `~/.config/systemd/user`) — the config base, not the `pcms`
/// config dir itself.
#[cfg(not(windows))]
fn systemd_unit_dir(cfg: &Config) -> PathBuf {
    config::config_dir(&cfg.home_dir)
        .parent()
        .map(|p| p.join("systemd/user"))
        .unwrap_or_else(|| cfg.home_dir.join(".config/systemd/user"))
}

fn cmd_enable(cfg: &Config, now: bool) -> ExitCode {
    #[cfg(windows)]
    {
        cmd_enable_windows(cfg, now)
    }
    #[cfg(not(windows))]
    {
        cmd_enable_systemd(cfg, now)
    }
}

#[cfg(not(windows))]
fn cmd_enable_systemd(cfg: &Config, now: bool) -> ExitCode {
    let unit_dir = systemd_unit_dir(cfg);
    let unit_path = unit_dir.join("pcms.service");
    if let Err(e) = fs::create_dir_all(&unit_dir) {
        return die(&format!("cannot create {}: {e}", unit_dir.display()));
    }
    let binary = own_binary_path();
    // No EnvironmentFile and no reference to the project directory: the
    // service reads its configuration from the config file
    // (the platform config dir; see `config`),
    // so the unit needs nothing but the binary. WorkingDirectory is the
    // state dir: `serve` runs with cwd = state dir, which is what the
    // PID-ownership guard checks — without it, `pcms status`/`stop`
    // would not recognise the service-started server as ours.
    let content = format!(
        "[Unit]\nDescription=pcms server\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\nWorkingDirectory={}\nExecStart={} serve\nRestart=on-failure\nRestartSec=5s\n\n[Install]\nWantedBy=default.target\n",
        cfg.state_dir.display(),
        binary
    );
    if let Err(e) = fs::write(&unit_path, content) {
        return die(&format!("cannot write {}: {e}", unit_path.display()));
    }
    println!("Wrote systemd user unit: {}", unit_path.display());
    // NOTE: `daemon-reload` takes no unit argument.
    for args in [&["daemon-reload"][..], &["enable", "pcms"][..]] {
        match systemctl(args) {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                eprintln!("ERROR: systemctl --user {} failed:", args.join(" "));
                eprintln!("{}", String::from_utf8_lossy(&out.stderr));
                return ExitCode::from(1);
            }
            Err(e) => return die(&format!("cannot run systemctl: {e}")),
        }
    }
    if now {
        match systemctl(&["start", "pcms"]) {
            Ok(out) if out.status.success() => println!("Started pcms service."),
            Ok(out) => {
                eprintln!("ERROR: systemctl --user start pcms failed:");
                eprintln!("{}", String::from_utf8_lossy(&out.stderr));
                return ExitCode::from(1);
            }
            Err(e) => return die(&format!("cannot run systemctl: {e}")),
        }
    }
    // Linger hint (never changed by us).
    let user = std::env::var("USER").unwrap_or_default();
    let linger = std::process::Command::new("loginctl")
        .args(["show-user", &user, "-p", "Linger"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    match linger.as_deref() {
        Some("Linger=no") => {
            println!(
                "Hint: lingering is off for {user}; the service stops at logout unless you run:"
            );
            println!("  sudo loginctl enable-linger {user}");
        }
        Some("Linger=yes") => {}
        _ => {
            println!("Hint: could not determine linger state; if the service should survive logout, run:");
            println!("  sudo loginctl enable-linger {user}");
        }
    }
    println!("Enabled pcms service (unit: {}).", unit_path.display());
    ExitCode::SUCCESS
}

fn cmd_disable() -> ExitCode {
    #[cfg(windows)]
    {
        cmd_disable_windows()
    }
    #[cfg(not(windows))]
    {
        cmd_disable_systemd()
    }
}

#[cfg(not(windows))]
fn cmd_disable_systemd() -> ExitCode {
    match systemctl(&["stop", "pcms"]) {
        Ok(out) if out.status.success() => println!("Stopped pcms service."),
        Ok(_) => println!("pcms service was not running."),
        Err(e) => {
            eprintln!("ERROR: cannot run systemctl: {e}");
            return ExitCode::from(1);
        }
    }
    match systemctl(&["disable", "pcms"]) {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            eprintln!("ERROR: systemctl --user disable pcms failed:");
            eprintln!("{}", String::from_utf8_lossy(&out.stderr));
            return ExitCode::from(1);
        }
        Err(e) => return die(&format!("cannot run systemctl: {e}")),
    }
    println!("Disabled pcms service. The unit file was left in place.");
    ExitCode::SUCCESS
}

fn cmd_skills(json_output: bool, output: Option<PathBuf>) -> ExitCode {
    // Skills are useful before `pcms init`, so a missing config renders
    // documented defaults. An existing but invalid config is an error:
    // silently describing the wrong safety posture would be worse.
    let cfg = match config::load() {
        Ok(cfg) => Some(cfg),
        Err(msg) => {
            let config_exists = config::config_path()
                .map(|path| path.exists())
                .unwrap_or(false);
            if config_exists {
                eprintln!("{msg}");
                return ExitCode::from(1);
            }
            None
        }
    };

    if json_output {
        match serde_json::to_string_pretty(&crate::skills::skill_bundle(cfg.as_ref())) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(e) => die(&format!("cannot render skills JSON: {e}")),
        }
    } else if let Some(output_dir) = output {
        let skill_dir = output_dir.join(crate::skills::SKILL_NAME);
        if let Err(e) = fs::create_dir_all(&skill_dir) {
            return die(&format!(
                "cannot create skill directory {}: {e}",
                skill_dir.display()
            ));
        }
        let path = skill_dir.join("SKILL.md");
        match fs::write(&path, crate::skills::render_skill_markdown(cfg.as_ref())) {
            Ok(()) => {
                println!("{}", path.display());
                ExitCode::SUCCESS
            }
            Err(e) => die(&format!("cannot write skill {}: {e}", path.display())),
        }
    } else {
        print!("{}", crate::skills::render_skill_markdown(cfg.as_ref()));
        ExitCode::SUCCESS
    }
}

pub async fn run_cli() -> ExitCode {
    let cli = Cli::parse();
    let Some(command) = cli.command else {
        // No args prints help (fallible write: piping to `head` must not
        // panic on EPIPE).
        let _ = Cli::command().print_help();
        let _ = writeln!(std::io::stdout());
        return ExitCode::SUCCESS;
    };
    // `init` and `disable` work without a config file; every other
    // command loads it first (a missing file fails with the exact path
    // and a pointer at `pcms init`).
    match command {
        Commands::Init => cmd_init(),
        Commands::Disable => cmd_disable(),
        Commands::Update { check, force } => crate::update::cmd_update(check, force).await,
        Commands::Skills { json, output } => cmd_skills(json, output),
        Commands::Serve => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            cmd_serve(cfg).await
        }
        Commands::Start => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            cmd_start(&cfg).await
        }
        Commands::Status => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            cmd_status(&cfg).await
        }
        Commands::Logs => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            cmd_logs(&cfg).await
        }
        Commands::Stop => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            cmd_stop(&cfg).await
        }
        Commands::Restart => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            cmd_restart(&cfg).await
        }
        Commands::RotateToken => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            cmd_rotate_token(&cfg).await
        }
        Commands::Tunnel { command } => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            match command {
                TunnelCommands::Enable => cmd_tunnel_enable(&cfg).await,
                TunnelCommands::Disable => cmd_tunnel_disable(&cfg).await,
                TunnelCommands::Status => cmd_tunnel_status(&cfg).await,
            }
        }
        Commands::Enable { now } => {
            let cfg = match load_config() {
                Ok(c) => c,
                Err(code) => return code,
            };
            cmd_enable(&cfg, now)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_log(tag: &str, content: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pcms-cli-log-test-{tag}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.log");
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn update_command_parses() {
        let cli = Cli::try_parse_from(["pcms", "update"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Update {
                check: false,
                force: false
            })
        ));
        let cli = Cli::try_parse_from(["pcms", "update", "--check"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Update {
                check: true,
                force: false
            })
        ));
        let cli = Cli::try_parse_from(["pcms", "update", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Commands::Update {
                check: false,
                force: true
            })
        ));
        assert!(Cli::try_parse_from(["pcms", "update", "--check", "--force"]).is_err());
    }

    #[test]
    fn last_lines_edges() {
        let path = tmp_log("edges", b"one\ntwo\nthree");
        assert_eq!(last_lines(&path, 2), ["two", "three"]); // no trailing NL
        assert_eq!(last_lines(&path, 100), ["one", "two", "three"]);
        assert!(last_lines(&path, 0).is_empty());
        assert!(last_lines(&PathBuf::from("/definitely/not/here"), 5).is_empty());
        let path = tmp_log("empty", b"");
        assert!(last_lines(&path, 5).is_empty());
    }

    #[test]
    fn last_lines_multi_mb() {
        // ~3 MiB of lines; only the tail is read back.
        let mut content = String::new();
        for i in 0..300_000 {
            content.push_str(&format!("line{i}\n"));
        }
        let path = tmp_log("big", content.as_bytes());
        assert_eq!(
            last_lines(&path, 3),
            ["line299997", "line299998", "line299999"]
        );
        assert_eq!(last_lines(&path, 1), ["line299999"]);
    }

    #[test]
    fn follow_chunk_bounded_and_resets_on_shrink() {
        let path = tmp_log("follow", b"0123456789");
        let mut offset = 0u64;
        assert_eq!(read_follow_chunk(&path, &mut offset, 4), b"0123");
        assert_eq!(offset, 4);
        assert_eq!(read_follow_chunk(&path, &mut offset, 100), b"456789");
        assert_eq!(offset, 10);
        assert!(read_follow_chunk(&path, &mut offset, 100).is_empty());
        // File shrank below offset (rotation): restart from 0.
        fs::write(&path, b"ab").unwrap();
        assert_eq!(read_follow_chunk(&path, &mut offset, 100), b"ab");
        assert_eq!(offset, 2);
    }

    #[test]
    fn windows_task_xml_escapes_and_restarts() {
        let xml = windows_task_xml(
            r"C:\Users\A & B\pcms.exe",
            Path::new(r"C:\Users\A & B\AppData\Local\pcms"),
        );
        assert!(
            xml.contains(r"<Command>C:\Users\A &amp; B\pcms.exe</Command>"),
            "{xml}"
        );
        assert!(xml.contains("<Arguments>serve</Arguments>"));
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains(
            "<RestartOnFailure><Interval>PT1M</Interval><Count>999</Count></RestartOnFailure>"
        ));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(!xml.contains("A & B"), "unescaped ampersand: {xml}");
        // UTF-16LE BOM encoding for schtasks /XML.
        let bytes = utf16le_bom("AB");
        assert_eq!(bytes, [0xFF, 0xFE, b'A', 0, b'B', 0]);
    }

    #[test]
    fn schtasks_and_taskkill_argv() {
        assert_eq!(
            schtasks_create_args(Path::new(r"C:\state\pcms-task.xml")),
            [
                "/Create",
                "/TN",
                "pcms",
                "/XML",
                r"C:\state\pcms-task.xml",
                "/F"
            ]
        );
        assert_eq!(schtasks_run_args(), ["/Run", "/TN", "pcms"]);
        assert_eq!(schtasks_end_args(), ["/End", "/TN", "pcms"]);
        assert_eq!(schtasks_delete_args(), ["/Delete", "/TN", "pcms", "/F"]);
        assert_eq!(schtasks_query_args(), ["/Query", "/TN", "pcms"]);
        assert_eq!(taskkill_args(4242, false), ["/PID", "4242", "/T"]);
        assert_eq!(taskkill_args(4242, true), ["/PID", "4242", "/T", "/F"]);
    }

    #[test]
    fn windows_identity_check() {
        let state = Path::new(r"C:\Users\me\AppData\Local\pcms");
        let argv = vec![r"C:\tools\pcms.exe".to_string(), "serve".to_string()];
        // Exact match, case-insensitive, verbatim prefix tolerated.
        assert!(windows_process_is_ours(
            "pcms.exe",
            Some(r"C:\TOOLS\PCMS.EXE"),
            &argv,
            Some(r"c:\users\me\appdata\local\pcms"),
            r"\\?\C:\tools\pcms.exe",
            state
        ));
        // Unreadable cwd: name+exe+serve still identifies it.
        assert!(windows_process_is_ours(
            "pcms.exe",
            Some(r"C:\tools\pcms.exe"),
            &argv,
            None,
            r"C:\tools\pcms.exe",
            state
        ));
        // Wrong name, wrong exe, no serve, other home's cwd: refuse.
        assert!(!windows_process_is_ours(
            "notepad.exe",
            Some(r"C:\tools\pcms.exe"),
            &argv,
            None,
            r"C:\tools\pcms.exe",
            state
        ));
        assert!(!windows_process_is_ours(
            "pcms.exe",
            Some(r"C:\other\pcms.exe"),
            &argv,
            None,
            r"C:\tools\pcms.exe",
            state
        ));
        assert!(!windows_process_is_ours(
            "pcms.exe",
            Some(r"C:\tools\pcms.exe"),
            &["pcms.exe".to_string(), "status".to_string()],
            None,
            r"C:\tools\pcms.exe",
            state
        ));
        assert!(!windows_process_is_ours(
            "pcms.exe",
            Some(r"C:\tools\pcms.exe"),
            &argv,
            Some(r"C:\Users\other\AppData\Local\pcms"),
            r"C:\tools\pcms.exe",
            state
        ));
        assert!(!windows_process_is_ours(
            "pcms.exe",
            None,
            &argv,
            None,
            r"C:\tools\pcms.exe",
            state
        ));
    }

    #[test]
    fn unidentified_server_message_stop_and_restart() {
        let msg = unidentified_server_message(
            "stop",
            "http://127.0.0.1:18765",
            Path::new("/cfg/pcms/conf.toml"),
            Path::new("/state/pcms"),
            Path::new("/state/pcms/run.pid"),
            None,
        );
        assert!(
            msg.contains("responding at http://127.0.0.1:18765"),
            "{msg}"
        );
        assert!(msg.contains("no pid file at /state/pcms/run.pid"), "{msg}");
        assert!(msg.contains("config: /cfg/pcms/conf.toml"), "{msg}");
        assert!(msg.contains("state dir: /state/pcms"), "{msg}");
        assert!(
            msg.contains("will not kill a process it cannot identify"),
            "{msg}"
        );
        assert!(msg.contains("XDG_CONFIG_HOME/XDG_STATE_HOME"), "{msg}");
        assert!(!msg.contains("already stopped"), "{msg}");
        assert!(!msg.contains("No second instance"), "{msg}");
        let msg = unidentified_server_message(
            "restart",
            "http://127.0.0.1:18765",
            Path::new("/cfg/pcms/conf.toml"),
            Path::new("/state/pcms"),
            Path::new("/state/pcms/run.pid"),
            Some(4242),
        );
        assert!(msg.contains("names pid 4242"), "{msg}");
        assert!(msg.contains("not verified"), "{msg}");
        assert!(msg.contains("No second instance was started."), "{msg}");
    }

    #[test]
    fn schtasks_create_failure_guidance_variants() {
        let msg =
            schtasks_create_failure_guidance("pcms", "", "ERROR: Access is denied.", Some(false));
        assert!(msg.contains("schtasks /Create /TN pcms failed"), "{msg}");
        assert!(msg.contains("Access is denied"), "{msg}");
        assert!(
            msg.contains("No existing Task Scheduler task named pcms"),
            "{msg}"
        );
        assert!(msg.contains("No login service was installed"), "{msg}");
        assert!(msg.contains("Run as administrator"), "{msg}");
        assert!(msg.contains("schtasks /Query /TN pcms"), "{msg}");
        assert!(msg.contains("Task Scheduler policy"), "{msg}");
        let msg = schtasks_create_failure_guidance("pcms", "out", "", Some(true));
        assert!(msg.contains("already exists"), "{msg}");
        assert!(msg.contains("out"), "{msg}");
        let msg = schtasks_create_failure_guidance("pcms", "", "", None);
        assert!(msg.contains("Could not query"), "{msg}");
    }
}
