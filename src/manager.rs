//! Backend for the separate `pcms-gui` manager binary.
//!
//! The GUI does not change or replace the `pcms` CLI. Server actions are
//! delegated to the sibling `pcms` executable so start/stop/restart and
//! start-on-login behaviour stays exactly the CLI behaviour. The only
//! platform exception is macOS start-on-login: the CLI's non-Windows path
//! is systemd-based, so the manager installs a LaunchAgent that runs the
//! sibling `pcms serve` instead.
//!
//! Snapshots never expose the bearer token. The config is loaded only for
//! bind address, paths, and the safety-posture summary.

use crate::config::{self, Config};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerState {
    Running,
    Stopped,
    Unhealthy,
    ConfigMissing,
    ConfigError,
}

impl ServerState {
    pub fn label(self) -> &'static str {
        match self {
            ServerState::Running => "Running",
            ServerState::Stopped => "Stopped",
            ServerState::Unhealthy => "Unhealthy",
            ServerState::ConfigMissing => "Config missing",
            ServerState::ConfigError => "Config error",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutostartState {
    Enabled,
    Disabled,
    Unknown(String),
}

impl AutostartState {
    pub fn label(&self) -> String {
        match self {
            AutostartState::Enabled => "Enabled".to_string(),
            AutostartState::Disabled => "Disabled".to_string(),
            AutostartState::Unknown(detail) => format!("Unknown ({detail})"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ManagerSnapshot {
    pub state: ServerState,
    pub detail: String,
    pub pid: Option<u32>,
    pub health_version: Option<String>,
    pub base_url: Option<String>,
    pub mcp_url: Option<String>,
    pub config_path: PathBuf,
    pub config_exists: bool,
    pub state_dir: PathBuf,
    pub posture: Option<String>,
    pub autostart: AutostartState,
    pub cli_path: Option<PathBuf>,
    pub logs: Vec<String>,
    /// Public-tunnel state for the Tunnel tab and the Overview
    /// quick reference. `None` when there is no usable config.
    /// Never carries credentials (see `crate::tunnel::TunnelInfo`).
    pub tunnel: Option<crate::tunnel::TunnelInfo>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagerAction {
    Init,
    Start,
    Stop,
    Restart,
    Enable,
    Disable,
    TunnelEnable,
    TunnelDisable,
}

impl ManagerAction {
    pub fn label(self) -> &'static str {
        match self {
            ManagerAction::Init => "Create config",
            ManagerAction::Start => "Start",
            ManagerAction::Stop => "Stop",
            ManagerAction::Restart => "Restart",
            ManagerAction::Enable => "Enable at login",
            ManagerAction::Disable => "Disable at login",
            ManagerAction::TunnelEnable => "Enable tunnel",
            ManagerAction::TunnelDisable => "Disable tunnel",
        }
    }

    fn cli_args(self) -> Option<&'static [&'static str]> {
        match self {
            ManagerAction::Init => Some(&["init"]),
            ManagerAction::Start => Some(&["start"]),
            ManagerAction::Stop => Some(&["stop"]),
            ManagerAction::Restart => Some(&["restart"]),
            ManagerAction::Enable => Some(&["enable"]),
            ManagerAction::Disable => Some(&["disable"]),
            ManagerAction::TunnelEnable => Some(&["tunnel", "enable"]),
            ManagerAction::TunnelDisable => Some(&["tunnel", "disable"]),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ActionResult {
    pub success: bool,
    pub message: String,
}

fn cli_file_name() -> &'static str {
    if cfg!(windows) {
        "pcms.exe"
    } else {
        "pcms"
    }
}

/// Find the `pcms` CLI: first beside `pcms-gui`, then on `PATH`.
pub fn locate_cli() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(cli_file_name());
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(cli_file_name()))
        .find(|candidate| candidate.is_file())
}

fn health_host(host: &str) -> &str {
    match host {
        "" | "0.0.0.0" | "::" | "[::]" => "127.0.0.1",
        other => other,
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
    format!("http://{}:{}", bracket(health_host(&cfg.host)), cfg.port)
}

fn parse_health_response(response: &str) -> Option<String> {
    let (head, body) = response.split_once("\r\n\r\n")?;
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    if value.get("status")?.as_str()? != "ok" {
        return None;
    }
    Some(
        value
            .get("version")
            .and_then(|version| version.as_str())
            .unwrap_or("unknown")
            .to_string(),
    )
}

fn health_version(cfg: &Config) -> Option<String> {
    let host = health_host(&cfg.host);
    let target = format!("{host}:{}", cfg.port);
    let addrs: Vec<SocketAddr> = target.to_socket_addrs().ok()?.collect();
    for addr in addrs {
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(700)) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(700)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(700)));
        let request = format!(
            "GET /health HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n\r\n",
            bracket(host),
            cfg.port
        );
        if stream.write_all(request.as_bytes()).is_err() {
            continue;
        }
        let mut response = String::new();
        if Read::by_ref(&mut stream)
            .take(16 * 1024)
            .read_to_string(&mut response)
            .is_err()
        {
            continue;
        }
        if let Some(version) = parse_health_response(&response) {
            return Some(version);
        }
    }
    None
}

fn pid_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // Signal 0 performs existence/permission checks without signalling.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(windows)]
    {
        use sysinfo::{Pid, System};
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        sys.process(Pid::from_u32(pid)).is_some()
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

fn read_pid(state_dir: &Path) -> Option<u32> {
    fs::read_to_string(state_dir.join("run.pid"))
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|pid| pid_is_alive(*pid))
}

fn tail_lines(path: &Path, max_lines: usize) -> Vec<String> {
    const MAX_BYTES: u64 = 256 * 1024;
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
        return Vec::new();
    };
    let start = len.saturating_sub(MAX_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<String> = text.lines().map(|line| line.to_string()).collect();
    let first = lines.len().saturating_sub(max_lines);
    lines[first..].to_vec()
}

fn collect_logs(state_dir: &Path) -> Vec<String> {
    let run = state_dir.join("run.log");
    let server = state_dir.join("server.log");
    let run_lines = tail_lines(&run, 100);
    let server_lines = tail_lines(&server, 100);
    let mut logs = Vec::new();
    if !run_lines.is_empty() && !server_lines.is_empty() {
        logs.push(format!("==> {} <==", run.display()));
    }
    logs.extend(run_lines);
    if !server_lines.is_empty() && !logs.is_empty() {
        logs.push(format!("==> {} <==", server.display()));
    }
    logs.extend(server_lines);
    if logs.len() > 180 {
        logs.drain(..logs.len() - 180);
    }
    logs
}

fn command_output(program: &str, args: &[&str]) -> Option<Output> {
    Command::new(program).args(args).output().ok()
}

#[cfg(target_os = "macos")]
const LAUNCH_AGENT_LABEL: &str = "com.pcms.server";

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn launch_agent_path(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents/com.pcms.server.plist")
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn launch_agent_plist(cli: &Path, state_dir: &Path) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
  <key>Label</key><string>com.pcms.server</string>\n\
  <key>ProgramArguments</key>\n  <array>\n    <string>{}</string>\n    <string>serve</string>\n  </array>\n\
  <key>WorkingDirectory</key><string>{}</string>\n\
  <key>RunAtLoad</key><true/>\n\
  <key>KeepAlive</key>\n  <dict><key>SuccessfulExit</key><false/></dict>\n\
  <key>StandardOutPath</key><string>{}</string>\n\
  <key>StandardErrorPath</key><string>{}</string>\n\
</dict>\n</plist>\n",
        xml_escape(&cli.to_string_lossy()),
        xml_escape(&state_dir.to_string_lossy()),
        xml_escape(&state_dir.join("run.log").to_string_lossy()),
        xml_escape(&state_dir.join("run.log").to_string_lossy()),
    )
}

/// Autostart state costs a subprocess spawn (`systemctl` /
/// `schtasks`) every time it is read, so snapshots cache it for
/// 30 s. The home directory never changes within one GUI process,
/// so the cache needs no key beyond the value and its age.
fn autostart_state_cached(home: Option<&Path>) -> AutostartState {
    static CACHE: OnceLock<Mutex<(Option<Instant>, AutostartState)>> = OnceLock::new();
    let cache = CACHE
        .get_or_init(|| Mutex::new((None, AutostartState::Unknown("loading\u{2026}".to_string()))));
    if let Ok(guard) = cache.lock() {
        if let (Some(when), state) = (&guard.0, &guard.1) {
            if when.elapsed() < Duration::from_secs(30) {
                return state.clone();
            }
        }
    }
    let state = autostart_state(home);
    if let Ok(mut guard) = cache.lock() {
        *guard = (Some(Instant::now()), state.clone());
    }
    state
}

fn autostart_state(home: Option<&Path>) -> AutostartState {
    #[cfg(target_os = "macos")]
    {
        match home {
            Some(home) if launch_agent_path(home).is_file() => AutostartState::Enabled,
            Some(_) => AutostartState::Disabled,
            None => AutostartState::Unknown("home directory unavailable".to_string()),
        }
    }
    #[cfg(windows)]
    {
        let _ = home;
        match command_output("schtasks.exe", &["/Query", "/TN", "pcms"]) {
            Some(output) if output.status.success() => AutostartState::Enabled,
            Some(_) => AutostartState::Disabled,
            None => AutostartState::Unknown("schtasks.exe unavailable".to_string()),
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = home;
        match command_output("systemctl", &["--user", "is-enabled", "pcms"]) {
            Some(output) => {
                let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
                match text.as_str() {
                    "enabled" | "enabled-runtime" => AutostartState::Enabled,
                    "disabled" | "not-found" => AutostartState::Disabled,
                    "" => AutostartState::Unknown(
                        String::from_utf8_lossy(&output.stderr).trim().to_string(),
                    ),
                    other => AutostartState::Unknown(other.to_string()),
                }
            }
            None => AutostartState::Unknown("systemctl unavailable".to_string()),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = home;
        AutostartState::Unknown("unsupported platform".to_string())
    }
}

/// Read the current manager state. This performs bounded local file and
/// loopback-health checks and is intended to run off the GUI thread.
pub fn snapshot() -> ManagerSnapshot {
    snapshot_with(true)
}

/// Light snapshot: everything except the log tails. The GUI
/// refreshes every two seconds, and re-reading up to 256 KiB of logs
/// that often is pure waste when the Logs tab is not even visible.
/// Log refreshes use the full [`snapshot`].
pub fn snapshot_light() -> ManagerSnapshot {
    snapshot_with(false)
}

/// Cheap initial snapshot for the first window frame: no config
/// load, no health check, no subprocess, no logs. The background
/// refresh replaces it within one tick, so the window opens
/// immediately instead of blocking on the first full snapshot.
pub fn initial_snapshot() -> ManagerSnapshot {
    let cli_path = locate_cli();
    let config_path = config::config_path().unwrap_or_else(|_| PathBuf::from("conf.toml"));
    let config_exists = config_path.is_file();
    let home = config::home_dir().ok();
    let state_dir = home
        .as_deref()
        .map(config::state_dir)
        .unwrap_or_else(|| PathBuf::from(".local/state/pcms"));
    ManagerSnapshot {
        state: if config_exists {
            ServerState::Stopped
        } else {
            ServerState::ConfigMissing
        },
        detail: "Loading\u{2026}".to_string(),
        pid: None,
        health_version: None,
        base_url: None,
        mcp_url: None,
        config_path,
        config_exists,
        state_dir,
        posture: None,
        autostart: AutostartState::Unknown("loading\u{2026}".to_string()),
        cli_path,
        logs: Vec::new(),
        tunnel: None,
    }
}

fn logs_for(include_logs: bool, state_dir: &Path) -> Vec<String> {
    if include_logs {
        collect_logs(state_dir)
    } else {
        Vec::new()
    }
}

fn snapshot_with(include_logs: bool) -> ManagerSnapshot {
    let cli_path = locate_cli();
    let home = config::home_dir().ok();
    let config_path = config::config_path().unwrap_or_else(|_| PathBuf::from("conf.toml"));
    let config_exists = config_path.is_file();
    let fallback_state_dir = home
        .as_deref()
        .map(config::state_dir)
        .unwrap_or_else(|| PathBuf::from(".local/state/pcms"));
    let autostart = autostart_state_cached(home.as_deref());

    if !config_exists {
        return ManagerSnapshot {
            state: ServerState::ConfigMissing,
            detail: "Create the config file to get started.".to_string(),
            pid: None,
            health_version: None,
            base_url: None,
            mcp_url: None,
            config_path,
            config_exists,
            state_dir: fallback_state_dir.clone(),
            posture: None,
            autostart,
            cli_path,
            logs: logs_for(include_logs, &fallback_state_dir),
            tunnel: None,
        };
    }

    let cfg = match config::load() {
        Ok(cfg) => cfg,
        Err(message) => {
            return ManagerSnapshot {
                state: ServerState::ConfigError,
                detail: message,
                pid: None,
                health_version: None,
                base_url: None,
                mcp_url: None,
                config_path,
                config_exists,
                state_dir: fallback_state_dir.clone(),
                posture: None,
                autostart,
                cli_path,
                logs: logs_for(include_logs, &fallback_state_dir),
                tunnel: None,
            };
        }
    };

    let base = base_url(&cfg);
    let pid = read_pid(&cfg.state_dir);
    let health = health_version(&cfg);
    let (state, detail) = match (&health, pid) {
        (Some(_), Some(pid)) => (
            ServerState::Running,
            format!("Server is responding at {base} (pid {pid})."),
        ),
        (Some(_), None) => (
            ServerState::Running,
            format!("A pcms server is responding at {base}."),
        ),
        (None, Some(pid)) => (
            ServerState::Unhealthy,
            format!("Process {pid} exists, but /health is not responding."),
        ),
        (None, None) => (ServerState::Stopped, "Server is not running.".to_string()),
    };

    ManagerSnapshot {
        state,
        detail,
        pid,
        health_version: health,
        mcp_url: Some(format!("{base}/mcp")),
        base_url: Some(base),
        config_path: cfg.config_path(),
        config_exists,
        state_dir: cfg.state_dir.clone(),
        posture: Some(crate::safety::posture_summary(&cfg)),
        autostart,
        cli_path,
        logs: logs_for(include_logs, &cfg.state_dir),
        tunnel: Some(crate::tunnel::info(&cfg)),
    }
}

fn output_message(output: &Output) -> String {
    let mut parts = Vec::new();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !stdout.is_empty() {
        parts.push(stdout);
    }
    if !stderr.is_empty() {
        parts.push(stderr);
    }
    let message = parts.join("\n");
    if message.chars().count() > 4000 {
        message.chars().take(4000).collect::<String>() + "…"
    } else if message.is_empty() {
        if output.status.success() {
            "Done.".to_string()
        } else {
            format!("Command failed with {}.", output.status)
        }
    } else {
        message
    }
}

fn run_cli_action(action: ManagerAction) -> ActionResult {
    let Some(cli) = locate_cli() else {
        return ActionResult {
            success: false,
            message: "Could not find the pcms CLI beside pcms-gui or on PATH.".to_string(),
        };
    };
    let Some(args) = action.cli_args() else {
        return ActionResult {
            success: false,
            message: "Unsupported manager action.".to_string(),
        };
    };
    match Command::new(&cli).args(args).output() {
        Ok(output) => ActionResult {
            success: output.status.success(),
            message: output_message(&output),
        },
        Err(error) => ActionResult {
            success: false,
            message: format!("Could not run {}: {error}", cli.display()),
        },
    }
}

#[cfg(target_os = "macos")]
fn launchctl_domain() -> String {
    let uid = unsafe { libc::getuid() };
    format!("gui/{uid}")
}

#[cfg(target_os = "macos")]
fn macos_enable() -> ActionResult {
    let Some(cli) = locate_cli() else {
        return ActionResult {
            success: false,
            message: "Could not find the pcms CLI beside pcms-gui or on PATH.".to_string(),
        };
    };
    let cfg = match config::load() {
        Ok(cfg) => cfg,
        Err(message) => {
            return ActionResult {
                success: false,
                message,
            };
        }
    };
    if let Err(error) = fs::create_dir_all(&cfg.state_dir) {
        return ActionResult {
            success: false,
            message: format!("Cannot create {}: {error}", cfg.state_dir.display()),
        };
    }
    let plist = launch_agent_path(&cfg.home_dir);
    if let Some(parent) = plist.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return ActionResult {
                success: false,
                message: format!("Cannot create {}: {error}", parent.display()),
            };
        }
    }
    if let Err(error) = fs::write(&plist, launch_agent_plist(&cli, &cfg.state_dir)) {
        return ActionResult {
            success: false,
            message: format!("Cannot write {}: {error}", plist.display()),
        };
    }
    let domain = launchctl_domain();
    let service = format!("{domain}/{LAUNCH_AGENT_LABEL}");
    let _ = Command::new("launchctl")
        .args(["bootout", &service])
        .output();
    match Command::new("launchctl")
        .args(["bootstrap", &domain, &plist.to_string_lossy()])
        .output()
    {
        Ok(output) if output.status.success() => {
            let _ = Command::new("launchctl")
                .args(["enable", &service])
                .output();
            ActionResult {
                success: true,
                message: format!("Enabled pcms LaunchAgent: {}", plist.display()),
            }
        }
        Ok(output) => ActionResult {
            success: false,
            message: output_message(&output),
        },
        Err(error) => ActionResult {
            success: false,
            message: format!("Could not run launchctl: {error}"),
        },
    }
}

#[cfg(target_os = "macos")]
fn macos_disable() -> ActionResult {
    let home = match config::home_dir() {
        Ok(home) => home,
        Err(message) => {
            return ActionResult {
                success: false,
                message,
            };
        }
    };
    let domain = launchctl_domain();
    let service = format!("{domain}/{LAUNCH_AGENT_LABEL}");
    let _ = Command::new("launchctl")
        .args(["bootout", &service])
        .output();
    let plist = launch_agent_path(&home);
    match fs::remove_file(&plist) {
        Ok(()) => ActionResult {
            success: true,
            message: "Disabled pcms LaunchAgent.".to_string(),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ActionResult {
            success: true,
            message: "pcms LaunchAgent was already disabled.".to_string(),
        },
        Err(error) => ActionResult {
            success: false,
            message: format!("Cannot remove {}: {error}", plist.display()),
        },
    }
}

/// Perform a manager action. This can block while the CLI starts or stops
/// the server, so the GUI runs it off the UI thread.
pub fn perform(action: ManagerAction) -> ActionResult {
    #[cfg(target_os = "macos")]
    {
        match action {
            ManagerAction::Enable => return macos_enable(),
            ManagerAction::Disable => return macos_disable(),
            _ => {}
        }
    }
    run_cli_action(action)
}

fn open_command(path: &Path) -> Command {
    #[cfg(windows)]
    {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", ""]).arg(path);
        command
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("open");
        command.arg(path);
        command
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        command
    }
    #[cfg(not(any(unix, windows)))]
    {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        command
    }
}

/// Open a file or folder with the platform's default application.
///
/// This intentionally does not use a `file://` URL: on Linux that can
/// be swallowed by the desktop portal without opening anything. The
/// opener is spawned directly (`xdg-open`, `open`, or Windows `start`)
/// and a short bounded wait surfaces immediate failures to the GUI.
pub fn open_path(path: &Path) -> ActionResult {
    if !path.exists() {
        let looks_like_file = path.extension().is_some();
        if looks_like_file {
            return ActionResult {
                success: false,
                message: format!("{} does not exist.", path.display()),
            };
        }
        if let Err(error) = fs::create_dir_all(path) {
            return ActionResult {
                success: false,
                message: format!("Cannot create {}: {error}", path.display()),
            };
        }
    }

    let child = match open_command(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return ActionResult {
                success: false,
                message: format!("Could not open {}: {error}", path.display()),
            };
        }
    };
    // Do not wait for the opener: `xdg-open` / `open` / `start` may
    // keep running (or keep its pipes open) for as long as the opened
    // app lives, and waiting for it held the GUI busy for up to 3 s.
    // The opener owns its own lifetime from here.
    drop(child);
    ActionResult {
        success: true,
        message: format!("Opening {}…", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_response_parsing() {
        let response = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"ok\",\"server\":\"pcms\",\"version\":\"0.12.0\"}";
        assert_eq!(parse_health_response(response).as_deref(), Some("0.12.0"));
        assert_eq!(
            parse_health_response("HTTP/1.1 401 Unauthorized\r\n\r\n{}"),
            None
        );
    }

    #[test]
    fn tunnel_actions_delegate_to_cli() {
        assert_eq!(
            ManagerAction::TunnelEnable.cli_args(),
            Some(&["tunnel", "enable"][..])
        );
        assert_eq!(
            ManagerAction::TunnelDisable.cli_args(),
            Some(&["tunnel", "disable"][..])
        );
        assert_eq!(ManagerAction::TunnelEnable.label(), "Enable tunnel");
        assert_eq!(ManagerAction::TunnelDisable.label(), "Disable tunnel");
    }

    #[test]
    fn snapshot_light_skips_logs() {
        // No config in the test environment, so the state is
        // ConfigMissing either way — the light snapshot just must
        // not pay for log tails.
        assert!(snapshot_light().logs.is_empty());
    }

    #[test]
    fn autostart_cached_returns_the_same_value_twice() {
        let first = autostart_state_cached(None);
        let second = autostart_state_cached(None);
        assert_eq!(first.label(), second.label());
    }

    #[test]
    fn open_path_missing_file_errors() {
        let result = open_path(Path::new("/definitely/not/here/pcms-gui-test.txt"));
        assert!(!result.success);
        assert!(
            result.message.contains("does not exist"),
            "{}",
            result.message
        );
    }

    #[test]
    fn open_command_targets_the_path() {
        let command = open_command(Path::new("/tmp/pcms config/conf.toml"));
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|arg| arg == "/tmp/pcms config/conf.toml"));
    }

    #[test]
    fn launch_agent_plist_escapes_paths() {
        let plist = launch_agent_plist(
            Path::new("/Applications/pcms & tools/pcms"),
            Path::new("/Users/test/Library/Application Support/pcms"),
        );
        assert!(plist.contains("pcms &amp; tools"));
        assert!(plist.contains("<string>serve</string>"));
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
    }
}
