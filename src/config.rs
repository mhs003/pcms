//! Configuration: a TOML file, the single source of truth.
//!
//! The file lives in the platform config dir (via the `dirs` crate):
//! Linux `$XDG_CONFIG_HOME/pcms/conf.toml`, else `~/.config/pcms/conf.toml`
//! (a relative `XDG_CONFIG_HOME` is ignored, per the XDG spec); Windows
//! `%APPDATA%\pcms\conf.toml`. On Windows, a legacy
//! `%USERPROFILE%\.config\pcms\conf.toml` is still used when the new
//! location has no `conf.toml` yet (see [`config_dir`]). It holds everything
//! the server needs: the bearer token (required), bind host/port, the
//! Host allowlist, and all resource caps — same setting names and
//! defaults as before, in TOML form.
//!
//! No environment variable configures the server. Legacy
//! `REMOTE_PC_MCP_*` variables, if present in the environment, are
//! ignored: loading the config prints a one-line note to stderr and
//! never reads them. (That is the point: a shell that exports the
//! production server's variables must not leak them into this binary.)
//!
//! Runtime state (PID file, launcher log, process registry, server log)
//! lives separately: Linux `$XDG_STATE_HOME/pcms/` (else
//! `~/.local/state/pcms/`), Windows `%LOCALAPPDATA%\pcms\`;
//! see [`Config::state_dir`].

use serde::Deserialize;
use std::env;
use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Prefix of the legacy environment variables. They are no longer read;
/// their presence only triggers the one-line ignore note.
pub const LEGACY_ENV_PREFIX: &str = "REMOTE_PC_MCP_";

/// File name of the configuration file inside the config dir.
pub const CONFIG_FILE_NAME: &str = "conf.toml";

/// Minimum acceptable bearer-token length. Shorter tokens are refused
/// at startup, rejected on reload, and never authorised against.
pub const MIN_TOKEN_LEN: usize = 32;

/// True iff `token` is long enough to serve with.
pub fn token_acceptable(token: &str) -> bool {
    token.len() >= MIN_TOKEN_LEN
}

#[derive(Debug, Clone)]
pub struct Config {
    pub token: String,
    pub host: String,
    pub port: u16,
    pub allowed_hosts: Vec<String>,
    pub max_shell_timeout: u64,
    pub max_read_bytes: u64,
    pub max_write_bytes: u64,
    pub max_download_bytes: u64,
    pub max_shell_output_bytes: u64,
    pub max_process_output_bytes: u64,
    pub auth_failure_limit: usize,
    pub max_concurrent_requests: usize,
    pub screen_max_edge: i64,
    pub screen_max_pixels: i64,
    /// `list_directory` entry cap (result carries `truncated: true`
    /// when collection stopped at the cap).
    pub max_list_entries: usize,
    /// `list_directory` recursive depth cap (root entries are depth 1).
    pub max_list_depth: usize,
    /// Safety controls (`[safety.*]` tables in conf.toml).
    pub safety: SafetyConfig,
    /// Public tunnel controls (`[tunnel]` table in conf.toml).
    pub tunnel: TunnelConfig,
    /// Directory holding `conf.toml` (Linux `$XDG_CONFIG_HOME/pcms` or
    /// `~/.config/pcms`; Windows `%APPDATA%\pcms`).
    pub config_dir: PathBuf,
    /// Directory holding runtime state (Linux `$XDG_STATE_HOME/pcms` or
    /// `~/.local/state/pcms`; Windows `%LOCALAPPDATA%\pcms`).
    pub state_dir: PathBuf,
    /// User's home directory, used for redaction.
    pub home_dir: PathBuf,
}

/// `[tunnel]`: optional public tunnel (OpenTunnel). Disabled by
/// default: enabling it publishes this server at a stable public
/// HTTPS hostname (identity persisted under `<state dir>/opentunnel`),
/// reachable by anyone who knows the URL. The bearer token is still
/// required for every MCP request; `/health` stays unauthenticated.
/// TLS terminates inside pcms, so the relay never sees plaintext or
/// the certificate private key. `api_url` points at a self-hosted
/// relay instead of the hosted default.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TunnelConfig {
    /// Publish the server through the public tunnel when serving.
    pub enabled: bool,
    /// Relay API base URL (self-hosted). `None` uses the hosted
    /// default (`https://opentunnel.xyz`). Must be http/https with a
    /// host and no credentials, query, or fragment.
    pub api_url: Option<String>,
}

/// Safety controls, grouped under the `[safety]` umbrella in conf.toml:
/// a `read_only` flag plus `[safety.network]`, `[safety.download]`,
/// `[safety.shell]`, `[safety.tools]`, `[safety.paths]`,
/// `[safety.kill]`, `[safety.process]`, and `[safety.audit]`. Every
/// default is the safe one; unknown keys are rejected at every level.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SafetyConfig {
    /// Only read tools (`read_file`, `list_directory`, `system_info`,
    /// `get_process_output`, `search_files`, `file_stat`,
    /// `list_processes`, `disk_usage`, `get_agent_skills`) are
    /// visible/callable, unless
    /// `[safety.tools] allow` explicitly lists more (deny still wins).
    pub read_only: bool,
    pub network: NetworkSafetyConfig,
    pub download: DownloadSafetyConfig,
    pub shell: ShellSafetyConfig,
    pub kill: KillSafetyConfig,
    pub process: ProcessSafetyConfig,
    pub tools: ToolsSafetyConfig,
    pub paths: PathsSafetyConfig,
    pub audit: AuditSafetyConfig,
}

/// `[safety.tools]`: tool visibility/callability. Precedence:
/// deny > allow > read_only. Denied (or non-allowlisted, or
/// non-read in read-only mode) tools are hidden from `tools/list`
/// and calls fail exactly like an unknown tool.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsSafetyConfig {
    /// When non-empty, only these tools are visible/callable.
    pub allow: Vec<String>,
    /// These tools are never visible/callable.
    pub deny: Vec<String>,
}

/// `[safety.paths]`: filesystem roots for file tools, download
/// destinations, screenshot save paths, and explicit shell/start
/// working directories. Deny wins; a non-empty allow list means the
/// target must be under an allow root. `~/` expands to the home dir;
/// relative roots resolve against the server's cwd. Always-on
/// protected paths (config/state dirs, `~/.ssh`, `~/.gnupg`, the
/// binary) apply on top — see `crate::safety`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PathsSafetyConfig {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

/// `[safety.audit]`: JSONL audit log at `<state_dir>/audit.log`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuditSafetyConfig {
    /// Default true. When enabled, mutating tools fail closed if the
    /// audit entry cannot be written before dispatch.
    pub enabled: bool,
}

impl Default for AuditSafetyConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// `[safety.process]`: background-process (`start_process`) caps.
/// Zero values fail closed: `max_processes = 0` denies every start,
/// a zero disk cap / TTL makes the watcher kill jobs immediately.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProcessSafetyConfig {
    /// Maximum concurrently tracked background processes.
    pub max_processes: usize,
    /// Per-stream on-disk cap for a job's stdout/stderr temp files;
    /// the watcher kills a running job whose file exceeds it. (The
    /// read side stays capped by `max_process_output_bytes`.)
    pub output_disk_cap_bytes: u64,
    /// Maximum job lifetime in seconds; the watcher kills a running
    /// job older than this.
    pub ttl_secs: u64,
}

impl Default for ProcessSafetyConfig {
    fn default() -> Self {
        Self {
            max_processes: 32,
            output_disk_cap_bytes: 10 * 1024 * 1024,
            ttl_secs: 86_400,
        }
    }
}

/// `[safety.shell] mode`: how `shell_exec` / `start_process` commands run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellMode {
    /// Default: no shell; the command is tokenized, shell
    /// metacharacters are rejected, argv[0]'s basename must be in
    /// `allowed_commands`, and argv is exec'd directly.
    #[default]
    Allowlist,
    /// Full shell (`sh -c` / `cmd.exe /C`): root-equivalent opt-in.
    Unrestricted,
    /// `shell_exec` / `start_process` always fail.
    Deny,
}

/// Default `[safety.shell] allowed_commands` on Unix: a generous
/// read-mostly set. Deliberately excludes network fetchers (curl/wget
/// — SSRF bypass), interpreters and shells (sh/bash/python/perl/ruby/
/// node), and git (hooks/config can execute code).
pub const DEFAULT_ALLOWED_COMMANDS: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "rg", "find", "echo", "pwd", "whoami", "date", "df", "du",
    "ps", "uname", "hostname", "wc", "sort", "uniq", "cut", "tr", "stat", "file", "which", "mkdir",
    "touch", "cp", "mv", "seq", "sleep", "true", "false", "test", "basename", "dirname",
    "realpath", "readlink", "id", "uptime", "free", "lsblk", "ip", "ping",
];

/// Default `[safety.shell] allowed_commands` on Windows: native
/// `System32` executables only, read-mostly. The Unix names above do
/// not work on Windows — most have no `.exe`, and `echo`/`dir`/`type`/
/// `copy`/`del`/`ver` are `cmd.exe` built-ins, not executables, so
/// allowlist mode (which execs argv directly, no shell) cannot run
/// them. Deliberately excluded: shells and interpreters (`cmd`,
/// `powershell`), GUI apps (`notepad` — `shell_exec` would wait on
/// the window), mutating/destructive tools (`taskkill`, `robocopy`,
/// `xcopy`, `route`, `arp`), interactive pagers (`more`), and network
/// fetchers (`curl` — SSRF bypass). `find`/`sort` are the Windows
/// `find.exe`/`sort.exe`: real executables, but their syntax differs
/// from the Unix tools of the same name.
pub const WINDOWS_DEFAULT_ALLOWED_COMMANDS: &[&str] = &[
    "hostname",
    "whoami",
    "systeminfo",
    "tasklist",
    "quser",
    "driverquery",
    "getmac",
    "ipconfig",
    "netstat",
    "ping",
    "where",
    "findstr",
    "find",
    "sort",
    "fc",
    "tree",
];

/// The default `[safety.shell] allowed_commands` for a platform.
/// Pure (platform passed in) so both sets are unit-testable anywhere;
/// the running server passes `cfg!(windows)`. An explicit
/// `allowed_commands` in `conf.toml` always overrides this default.
pub fn default_allowed_commands(windows: bool) -> &'static [&'static str] {
    if windows {
        WINDOWS_DEFAULT_ALLOWED_COMMANDS
    } else {
        DEFAULT_ALLOWED_COMMANDS
    }
}

/// `[safety.shell]`: shell execution controls.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShellSafetyConfig {
    pub mode: ShellMode,
    /// Commands allowed in allowlist mode (basename match). An empty
    /// list denies every command.
    pub allowed_commands: Vec<String>,
    /// Commands refused in every shell mode, even when they would
    /// otherwise be allowed: deny wins over the allowlist and over
    /// `unrestricted` mode. Empty (default) denies nothing. Matched
    /// by basename, so `rm` also blocks `/usr/bin/rm`.
    pub denied_commands: Vec<String>,
}

impl Default for ShellSafetyConfig {
    fn default() -> Self {
        Self {
            mode: ShellMode::Allowlist,
            allowed_commands: default_allowed_commands(cfg!(windows))
                .iter()
                .map(|s| s.to_string())
                .collect(),
            denied_commands: vec![],
        }
    }
}

/// `[safety.network]`: network reach of server-initiated requests.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkSafetyConfig {
    /// Allow downloads from non-public addresses (loopback, private,
    /// link-local, ...). Default false: `download_file` is SSRF-guarded
    /// and only public addresses are reachable. This skips IP
    /// classification only; scheme/credential/host checks still apply.
    pub allow_private: bool,
}

/// `[safety.kill]`: `kill_process` target restrictions.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KillSafetyConfig {
    /// Allow `kill_process` on PIDs not started via `start_process`.
    /// Default false: only tracked jobs (identity-verified by start
    /// time) can be killed. Even when true, PID 1, the server itself,
    /// and (on Unix) members of the server's process group are always
    /// refused, and an untracked PID is killed alone, never its tree.
    pub allow_untracked: bool,
}

/// `[safety.download]`: `download_file` target restrictions.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DownloadSafetyConfig {
    /// Hosts `download_file` may fetch from (exact or subdomain match).
    /// Empty (default) allows any host that passes the SSRF guard.
    pub allowed_hosts: Vec<String>,
}

impl Config {
    /// Full path of the configuration file.
    pub fn config_path(&self) -> PathBuf {
        self.config_dir.join(CONFIG_FILE_NAME)
    }

    /// Background-process registry file.
    pub fn procs_file(&self) -> PathBuf {
        self.state_dir.join("procs.json")
    }

    /// Server (application) log file.
    pub fn log_file(&self) -> PathBuf {
        self.state_dir.join("server.log")
    }

    /// Audit log file (JSONL, see `crate::audit`).
    pub fn audit_file(&self) -> PathBuf {
        self.state_dir.join("audit.log")
    }
}

/// The user's home directory (via the `dirs` crate: `$HOME` on Linux,
/// the profile folder on Windows; `HOME`/`USERPROFILE` env as fallback).
/// An error here is fatal: the path fallbacks are anchored at home.
pub fn home_dir() -> Result<PathBuf, String> {
    if let Some(home) = dirs::home_dir() {
        if !home.as_os_str().is_empty() {
            return Ok(home);
        }
    }
    for var in ["HOME", "USERPROFILE"] {
        if let Ok(v) = env::var(var) {
            if !v.is_empty() {
                return Ok(PathBuf::from(v));
            }
        }
    }
    Err("ERROR: cannot determine home directory: HOME is not set".to_string())
}

/// An XDG base override: `$VAR/pcms` when the value is set, non-empty
/// and absolute; otherwise `None` (a relative value is ignored, per
/// the XDG spec). Pure helper so path resolution is unit-testable
/// with injected bases.
fn xdg_override(value: Option<&str>) -> Option<PathBuf> {
    let v = value?;
    let p = PathBuf::from(v);
    if !v.is_empty() && p.is_absolute() {
        Some(p.join("pcms"))
    } else {
        None
    }
}

/// Resolve the config dir from injected bases: an absolute
/// `XDG_CONFIG_HOME` wins (Linux, and the test harness's temp dirs);
/// else the platform config dir (`dirs::config_dir()`: `~/.config` on
/// Linux, `%APPDATA%` on Windows); else `<home>/.config/pcms`.
pub fn resolve_config_dir(
    xdg_config_home: Option<&str>,
    platform_config_dir: Option<PathBuf>,
    home: &Path,
) -> PathBuf {
    if let Some(dir) = xdg_override(xdg_config_home) {
        return dir;
    }
    match platform_config_dir {
        Some(base) => base.join("pcms"),
        None => home.join(".config").join("pcms"),
    }
}

/// Resolve the state dir from injected bases: an absolute
/// `XDG_STATE_HOME` wins; else the platform state dir
/// (`dirs::state_dir()`: `~/.local/state` on Linux, `None` on
/// Windows); else the platform local-data dir
/// (`dirs::data_local_dir()`: `%LOCALAPPDATA%` on Windows); else
/// `<home>/.local/state/pcms`.
pub fn resolve_state_dir(
    xdg_state_home: Option<&str>,
    platform_state_dir: Option<PathBuf>,
    platform_data_local_dir: Option<PathBuf>,
    home: &Path,
) -> PathBuf {
    if let Some(dir) = xdg_override(xdg_state_home) {
        return dir;
    }
    match platform_state_dir.or(platform_data_local_dir) {
        Some(base) => base.join("pcms"),
        None => home.join(".local/state").join("pcms"),
    }
}

/// The pre-`dirs` config dir: `<home>/.config/pcms` (on Windows that
/// was `%USERPROFILE%\.config\pcms`).
pub fn legacy_config_dir(home: &Path) -> PathBuf {
    home.join(".config").join("pcms")
}

/// Legacy migration choice: when the resolved config dir has no
/// `conf.toml` yet but the legacy dir does, keep using the legacy dir
/// so an existing Windows install keeps its token/settings instead of
/// silently starting over. Pure helper; existence is injected.
pub fn choose_config_dir(
    resolved: PathBuf,
    legacy: PathBuf,
    resolved_has_conf: bool,
    legacy_has_conf: bool,
) -> PathBuf {
    if !resolved_has_conf && legacy_has_conf && resolved != legacy {
        legacy
    } else {
        resolved
    }
}

/// Directory holding `conf.toml`. On Windows the legacy
/// `%USERPROFILE%\.config\pcms\conf.toml` still wins when
/// `%APPDATA%\pcms\conf.toml` does not exist yet (migration: move
/// the file to the new location to switch; `pcms init` refuses while
/// either exists). On Linux the resolved dir is used as-is, so an
/// explicit `XDG_CONFIG_HOME` is never hijacked by a legacy file.
pub fn config_dir(home: &Path) -> PathBuf {
    let resolved = resolve_config_dir(
        env::var("XDG_CONFIG_HOME").ok().as_deref(),
        dirs::config_dir(),
        home,
    );
    #[cfg(windows)]
    {
        let legacy = legacy_config_dir(home);
        let resolved_has_conf = resolved.join(CONFIG_FILE_NAME).exists();
        let legacy_has_conf = legacy.join(CONFIG_FILE_NAME).exists();
        choose_config_dir(resolved, legacy, resolved_has_conf, legacy_has_conf)
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Directory holding runtime state.
pub fn state_dir(home: &Path) -> PathBuf {
    resolve_state_dir(
        env::var("XDG_STATE_HOME").ok().as_deref(),
        dirs::state_dir(),
        dirs::data_local_dir(),
        home,
    )
}

/// Full path of the configuration file, resolved from the environment.
pub fn config_path() -> Result<PathBuf, String> {
    Ok(config_dir(&home_dir()?).join(CONFIG_FILE_NAME))
}

/// Generate a fresh bearer token: 32 random bytes, hex-encoded.
/// `rand::random` draws from the thread-local CSPRNG, which is seeded
/// from the OS RNG — the `rand` equivalent of `OsRng` (removed in
/// rand 0.9+).
pub fn generate_token() -> String {
    let buf: [u8; 32] = rand::random();
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The commented `conf.toml` template `pcms init` writes: every setting
/// at its default, commented out, except `token`, which holds the
/// freshly generated token. It must parse back to the defaults.
pub fn default_conf_toml(token: &str) -> String {
    // The commented example shows this platform's default list, so a
    // Windows template never suggests Unix names that cannot run there.
    let allowed_commands = default_allowed_commands(cfg!(windows))
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"# pcms configuration file.
# Location: the pcms config dir (Linux: $XDG_CONFIG_HOME/pcms or
# ~/.config/pcms; Windows: %APPDATA%\pcms).
# This file is the only source of settings: environment variables are
# ignored. Restart the server (or run `pcms restart`) after changing it.
# Unknown keys are rejected: a typo fails startup with a clear error.

# Required: bearer token clients must present. Keep it secret.
# Generate a fresh one with: openssl rand -hex 32
token = "{token}"

# Bind address. Default 127.0.0.1 (loopback only: reachable from this
# machine, e.g. through a trusted tunnel/VPN). Set host = "0.0.0.0"
# explicitly to listen on all interfaces (LAN-reachable) -- only on a
# network you control, and keep the token secret: anyone who can reach
# the port and present the token can control this machine. A specific
# Tailscale/LAN IP restricts reach to that interface.
# host = "127.0.0.1"

# Listen port.
# port = 8765

# Allowlist for Host-header (DNS-rebinding) protection. Empty disables it.
# Either a list or a comma-separated string.
# allowed_hosts = []

# Hard cap (seconds) on a shell_exec timeout argument.
# max_shell_timeout = 600

# Size caps in bytes.
# max_read_bytes = 52428800
# max_write_bytes = 52428800
# max_download_bytes = 2147483648
# max_shell_output_bytes = 1048576
# max_process_output_bytes = 1048576

# Failed-auth attempts allowed per client IP per 60 s window before
# further attempts get 429. Behind a tunnel that presents one shared
# source IP, all clients share one bucket.
# auth_failure_limit = 20

# Maximum requests handled concurrently; excess requests get 503.
# /health is exempt from both limits.
# max_concurrent_requests = 32

# Screenshot size limits (pixels). 0 disables that limit.
# screen_max_edge = 1568
# screen_max_pixels = 1150000

# list_directory caps: at most this many entries (result then carries
# "truncated": true), recursing at most this deep (root entries = 1).
# max_list_entries = 10000
# max_list_depth = 32

# Public tunnel (OpenTunnel), off by default. `pcms tunnel enable`
# turns this on and provisions a stable public HTTPS hostname;
# anyone who knows the URL can reach this server, and the bearer
# token is still required for every MCP request. TLS terminates
# inside pcms, so the relay never sees plaintext. Set api_url to
# use a self-hosted relay instead of the hosted default.
# [tunnel]
# enabled = false
# api_url = "https://opentunnel.xyz"

# Safety: download_file is SSRF-guarded by default (public addresses
# only, http/https, no URL credentials, every redirect re-checked).
# Uncomment to allow downloads from loopback/private addresses:
# [safety.network]
# allow_private = true

# Restrict download_file to these hosts (exact or subdomain match).
# Empty allows any host that passes the SSRF guard.
# [safety.download]
# allowed_hosts = []

# Shell execution for shell_exec / start_process. Default "allowlist":
# no shell, metacharacters (pipes, redirects, ;, $(), ...) rejected,
# argv[0] must be in allowed_commands, exec'd directly.
# The default allowed_commands are platform-native: Unix tools on
# Unix, System32 .exe tools on Windows (Unix names and cmd.exe
# built-ins like echo/dir/type are not executables and cannot run
# in allowlist mode on Windows). Full paths match by basename, e.g.
# C:\Windows\System32\ping.exe matches "ping" on Windows.
# "unrestricted" = full sh -c / cmd.exe /C (root-equivalent opt-in).
# "deny" = shell tools always fail.
# kill_process may only kill jobs started via start_process (verified
# by process start time, so a reused PID is never killed). Uncomment
# to also allow killing other PIDs (alone, never their tree; PID 1,
# the server itself, and its process group stay refused):
# [safety.kill]
# allow_untracked = true

# Background-process caps: at most max_processes tracked jobs; a
# watcher kills a running job whose stdout/stderr temp file exceeds
# output_disk_cap_bytes or that lives longer than ttl_secs.
# [safety.process]
# max_processes = 32
# output_disk_cap_bytes = 10485760
# ttl_secs = 86400

# Read-only mode: only read_file, list_directory, system_info,
# get_process_output, search_files, file_stat, list_processes and
# disk_usage and get_agent_skills are visible/callable.
# [safety]
# read_only = true
#
# Tool allow/deny lists (deny wins over allow, allow wins over
# read_only). Denied tools are hidden from tools/list and calls fail
# like an unknown tool. Names are validated at startup.
# [safety.tools]
# allow = []
# deny = []
#
# Path roots for file tools / download destinations / screenshot
# save paths / explicit working dirs (deny wins; non-empty allow =
# target must be under an allow root). The pcms config/state dirs,
# ~/.ssh and ~/.gnupg are always protected on top of this.
# [safety.paths]
# allow = []
# deny = []
#
# JSONL audit log at <state dir>/audit.log (arguments redacted and
# truncated; file contents never logged). Mutating tools fail
# closed when an audit write fails.
# [safety.audit]
# enabled = true
#
# [safety.shell]
# mode = "allowlist"
# allowed_commands = [{allowed_commands}]
# denied_commands = []  # refused in every mode, even unrestricted;
# e.g. denied_commands = ["rm"] blocks rm (and /usr/bin/rm, sudo rm,
# and rm after ; or &&) while everything else still runs. A block
# list, not a sandbox: deletion is still possible via other tools
# (python, mv, delete_file), so treat it as a guard rail.
"#
    )
}

/// Legacy `REMOTE_PC_MCP_*` variable names present in the given
/// environment (names only, never values). Pure helper so it is
/// unit-testable; [`load`] passes the real process environment.
pub fn legacy_vars_in<I>(vars: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    vars.into_iter()
        .filter(|k| k.starts_with(LEGACY_ENV_PREFIX))
        .collect()
}

/// Legacy variable names present in this process's environment.
pub fn legacy_env_vars_present() -> Vec<String> {
    legacy_vars_in(env::vars_os().map(|(k, _)| k.to_string_lossy().into_owned()))
}

/// One-line stderr note when legacy variables are present. They are
/// ignored; the config file is the only source of settings.
fn warn_legacy_env(path: &Path) {
    let present = legacy_env_vars_present();
    if !present.is_empty() {
        eprintln!(
            "NOTE: ignoring {} legacy REMOTE_PC_MCP_* environment variable(s); configuration comes from {}",
            present.len(),
            path.display()
        );
    }
}

fn default_host() -> String {
    // Loopback by default: LAN/all-interfaces exposure is an explicit
    // opt-in (`host = "0.0.0.0"` in conf.toml), never the default.
    "127.0.0.1".to_string()
}

fn default_port() -> u32 {
    8765
}

fn default_max_shell_timeout() -> u64 {
    600
}

fn default_max_read_bytes() -> u64 {
    50 * 1024 * 1024
}

fn default_max_write_bytes() -> u64 {
    50 * 1024 * 1024
}

fn default_max_download_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}

/// Default per-stream `shell_exec` output cap: 1 MiB. The screenshot
/// capture chain passes this directly; `shell_exec` itself is
/// configurable via `max_shell_output_bytes` in conf.toml.
pub(crate) const DEFAULT_MAX_SHELL_OUTPUT_BYTES: u64 = 1024 * 1024;

fn default_max_shell_output_bytes() -> u64 {
    DEFAULT_MAX_SHELL_OUTPUT_BYTES
}

fn default_max_process_output_bytes() -> u64 {
    1024 * 1024
}

fn default_auth_failure_limit() -> usize {
    20
}

fn default_max_concurrent_requests() -> usize {
    32
}

fn default_screen_max_edge() -> i64 {
    1568
}

fn default_screen_max_pixels() -> i64 {
    1_150_000
}

fn default_max_list_entries() -> usize {
    10_000
}

fn default_max_list_depth() -> usize {
    32
}

/// `allowed_hosts` accepts either a TOML array of strings or a single
/// comma-separated string (the old form, so a migrated value pastes in).
fn de_allowed_hosts<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StrOrSeq {
        Str(String),
        Seq(Vec<String>),
    }
    match StrOrSeq::deserialize(deserializer)? {
        StrOrSeq::Str(s) => Ok(s
            .split(',')
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect()),
        StrOrSeq::Seq(v) => Ok(v),
    }
}

/// The on-disk shape of `conf.toml`. Every key except `token` has a
/// default; unknown keys are rejected so a typo fails loudly instead
/// of silently doing nothing.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    token: String,
    #[serde(default = "default_host")]
    host: String,
    #[serde(default = "default_port")]
    port: u32,
    #[serde(default, deserialize_with = "de_allowed_hosts")]
    allowed_hosts: Vec<String>,
    #[serde(default = "default_max_shell_timeout")]
    max_shell_timeout: u64,
    #[serde(default = "default_max_read_bytes")]
    max_read_bytes: u64,
    #[serde(default = "default_max_write_bytes")]
    max_write_bytes: u64,
    #[serde(default = "default_max_download_bytes")]
    max_download_bytes: u64,
    #[serde(default = "default_max_shell_output_bytes")]
    max_shell_output_bytes: u64,
    #[serde(default = "default_max_process_output_bytes")]
    max_process_output_bytes: u64,
    #[serde(default = "default_auth_failure_limit")]
    auth_failure_limit: usize,
    #[serde(default = "default_max_concurrent_requests")]
    max_concurrent_requests: usize,
    #[serde(default = "default_screen_max_edge")]
    screen_max_edge: i64,
    #[serde(default = "default_screen_max_pixels")]
    screen_max_pixels: i64,
    #[serde(default = "default_max_list_entries")]
    max_list_entries: usize,
    #[serde(default = "default_max_list_depth")]
    max_list_depth: usize,
    #[serde(default)]
    safety: SafetyConfig,
    #[serde(default)]
    tunnel: TunnelConfig,
}

/// Load configuration from the resolved config path.
///
/// A missing `conf.toml` fails with an error naming the exact path and
/// pointing at `pcms init`. A token that is missing or empty is NOT an
/// error here — the CLI's strict token check refuses it (missing and
/// placeholder) with a config-aware message, and the server core
/// refuses an empty token — so commands that do not need a token
/// (`status`, `stop`, `logs`) still work.
pub fn load() -> Result<Config, String> {
    let home = home_dir()?;
    let cfg_dir = config_dir(&home);
    let st_dir = state_dir(&home);
    load_from(&cfg_dir.join(CONFIG_FILE_NAME), &cfg_dir, &st_dir, &home)
}

/// Load configuration from an explicit path (same rules as [`load`],
/// without environment resolution — used by the tests).
pub fn load_from(
    path: &Path,
    cfg_dir: &Path,
    st_dir: &Path,
    home: &Path,
) -> Result<Config, String> {
    warn_legacy_env(path);
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(format!(
                "ERROR: config file not found: {}. Run `pcms init` to create it.",
                path.display()
            ));
        }
        Err(e) => {
            return Err(format!(
                "ERROR: cannot read config file {}: {e}",
                path.display()
            ));
        }
    };
    let file: FileConfig = toml::from_str(&content)
        .map_err(|e| format!("ERROR: cannot parse config file {}: {e}", path.display()))?;
    validate(&file, path)?;
    // Normalise the Host allowlist to canonical form (lowercase, one
    // trailing dot stripped, bracketed IPv6) once, at load.
    let allowed_hosts: Vec<String> = file
        .allowed_hosts
        .iter()
        .filter_map(|h| crate::auth::parse_host(h).map(|p| p.canonical()))
        .collect();
    Ok(Config {
        token: file.token,
        host: file.host,
        port: file.port as u16,
        allowed_hosts,
        max_shell_timeout: file.max_shell_timeout,
        max_read_bytes: file.max_read_bytes,
        max_write_bytes: file.max_write_bytes,
        max_download_bytes: file.max_download_bytes,
        max_shell_output_bytes: file.max_shell_output_bytes,
        max_process_output_bytes: file.max_process_output_bytes,
        auth_failure_limit: file.auth_failure_limit,
        max_concurrent_requests: file.max_concurrent_requests,
        screen_max_edge: file.screen_max_edge,
        screen_max_pixels: file.screen_max_pixels,
        max_list_entries: file.max_list_entries,
        max_list_depth: file.max_list_depth,
        safety: file.safety,
        tunnel: file.tunnel,
        config_dir: cfg_dir.to_path_buf(),
        state_dir: st_dir.to_path_buf(),
        home_dir: home.to_path_buf(),
    })
}

/// Range-check every numeric setting (and the Host allowlist) so a
/// typo fails startup with a clear error instead of silently
/// disabling a cap or wrapping a value. Zero safety-process caps
/// keep their documented fail-closed meaning and stay allowed.
fn validate(file: &FileConfig, path: &Path) -> Result<(), String> {
    fn err(path: &Path, field: &str, value: impl std::fmt::Display, rule: &str) -> String {
        format!(
            "ERROR: {field} out of range in {}: {value} (must be {rule})",
            path.display()
        )
    }
    if file.port == 0 || file.port > 65535 {
        return Err(err(path, "port", file.port, "1-65535"));
    }
    if file.host.trim().is_empty()
        || file
            .host
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "ERROR: host is empty or invalid in {}: {:?}",
            path.display(),
            file.host
        ));
    }
    if !(1..=86_400).contains(&file.max_shell_timeout) {
        return Err(err(
            path,
            "max_shell_timeout",
            file.max_shell_timeout,
            "1-86400",
        ));
    }
    // Byte caps: > 0, with sane ceilings (read/write are held in
    // memory; output caps likewise; downloads stream to disk).
    for (field, value, ceiling) in [
        ("max_read_bytes", file.max_read_bytes, 1024 * 1024 * 1024),
        ("max_write_bytes", file.max_write_bytes, 1024 * 1024 * 1024),
        (
            "max_download_bytes",
            file.max_download_bytes,
            1024 * 1024 * 1024 * 1024,
        ),
        (
            "max_shell_output_bytes",
            file.max_shell_output_bytes,
            64 * 1024 * 1024,
        ),
        (
            "max_process_output_bytes",
            file.max_process_output_bytes,
            64 * 1024 * 1024,
        ),
    ] {
        if value == 0 || value > ceiling {
            return Err(err(path, field, value, &format!("1-{ceiling}")));
        }
    }
    if !(0..=65_536).contains(&file.screen_max_edge) {
        return Err(err(
            path,
            "screen_max_edge",
            file.screen_max_edge,
            "0-65536",
        ));
    }
    if !(0..=1_000_000_000).contains(&file.screen_max_pixels) {
        return Err(err(
            path,
            "screen_max_pixels",
            file.screen_max_pixels,
            "0-1000000000",
        ));
    }
    if file.max_list_entries > 10_000_000 {
        return Err(err(
            path,
            "max_list_entries",
            file.max_list_entries,
            "0-10000000",
        ));
    }
    if file.max_list_depth > 1024 {
        return Err(err(path, "max_list_depth", file.max_list_depth, "0-1024"));
    }
    if file.auth_failure_limit == 0 || file.auth_failure_limit > 100_000 {
        return Err(err(
            path,
            "auth_failure_limit",
            file.auth_failure_limit,
            "1-100000",
        ));
    }
    if file.max_concurrent_requests == 0 || file.max_concurrent_requests > 10_000 {
        return Err(err(
            path,
            "max_concurrent_requests",
            file.max_concurrent_requests,
            "1-10000",
        ));
    }
    let proc_cfg = &file.safety.process;
    if proc_cfg.max_processes > 10_000 {
        return Err(err(
            path,
            "safety.process.max_processes",
            proc_cfg.max_processes,
            "0-10000",
        ));
    }
    if proc_cfg.output_disk_cap_bytes > 1024 * 1024 * 1024 {
        return Err(err(
            path,
            "safety.process.output_disk_cap_bytes",
            proc_cfg.output_disk_cap_bytes,
            "0-1073741824",
        ));
    }
    if proc_cfg.ttl_secs > 31_536_000 {
        return Err(err(
            path,
            "safety.process.ttl_secs",
            proc_cfg.ttl_secs,
            "0-31536000",
        ));
    }
    let known_tools = crate::TOOL_NAMES;
    for name in file
        .safety
        .tools
        .allow
        .iter()
        .chain(file.safety.tools.deny.iter())
    {
        if !known_tools.contains(&name.as_str()) {
            return Err(format!(
                "ERROR: unknown tool name in [safety.tools] in {}: {name:?}",
                path.display()
            ));
        }
    }
    for root in file
        .safety
        .paths
        .allow
        .iter()
        .chain(file.safety.paths.deny.iter())
    {
        if root.trim().is_empty() {
            return Err(format!(
                "ERROR: empty path root in [safety.paths] in {}",
                path.display()
            ));
        }
    }
    if let Some(api_url) = &file.tunnel.api_url {
        if let Err(reason) = validate_tunnel_api_url(api_url) {
            return Err(format!(
                "ERROR: tunnel.api_url is invalid in {}: {api_url:?} ({reason})",
                path.display()
            ));
        }
    }
    for host in &file.allowed_hosts {
        if crate::auth::parse_host(host).is_none() {
            return Err(format!(
                "ERROR: allowed_hosts entry is not a valid host[:port] in {}: {host:?}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Validate a `[tunnel] api_url` value: an http/https URL with a
/// host and no credentials, query, or fragment (credentials would
/// otherwise be printed by `pcms tunnel status` and shown in the
/// GUI). Pure so it is unit-testable.
pub fn validate_tunnel_api_url(value: &str) -> Result<(), String> {
    let url = url::Url::parse(value.trim()).map_err(|e| format!("not a valid URL: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("scheme must be http or https".to_string());
    }
    if url.host_str().is_none() {
        return Err("URL must have a host".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URL must not contain credentials".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("URL must not contain a query or fragment".to_string());
    }
    Ok(())
}

/// Replace the `token = "..."` line in the config file at `path` with
/// `new_token`, IN PLACE: every other line — settings, comments, blank
/// lines, formatting — is preserved byte-for-byte, and a file with no
/// `token` line gets one appended. The file is first parsed (a malformed
/// file is an error and is left untouched), the result is validated by
/// parsing it back, and the write is atomic (temp file in the same
/// directory + rename) with mode 0600. The token is never logged.
pub fn rotate_token_in_file(path: &Path, new_token: &str) -> Result<(), String> {
    let content = read_config_file(path)?;
    let new_content = replace_token_line(path, &content, new_token)?;
    atomic_write_config(path, &new_content, "rotate")
}

/// Read the config file for an in-place rewrite, with the same
/// missing-file guidance as the loader.
fn read_config_file(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Ok(c) => Ok(c),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(format!(
            "ERROR: config file not found: {}. Run `pcms init` to create it.",
            path.display()
        )),
        Err(e) => Err(format!(
            "ERROR: cannot read config file {}: {e}",
            path.display()
        )),
    }
}

/// Atomically replace the config file at `path` with `content`:
/// unique temp file in the same directory (mode 0600) + rename, so a
/// crash cannot publish a half-written config. `tag` names the
/// operation in the temp file name.
fn atomic_write_config(path: &Path, content: &str, tag: &str) -> Result<(), String> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut attempt = 0;
    let tmp_path = loop {
        let name = if attempt == 0 {
            format!(".conf.toml.{tag}-{}", std::process::id())
        } else {
            format!(".conf.toml.{tag}-{}-{attempt}", std::process::id())
        };
        let candidate = dir.join(name);
        match create_token_temp(&candidate, content) {
            Ok(()) => break candidate,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(e) => {
                return Err(format!("ERROR: cannot write {}: {e}", candidate.display()));
            }
        }
    };
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("ERROR: cannot replace {}: {e}", path.display()));
    }
    Ok(())
}

/// Write `content` to a fresh temp file with mode 0600 and flush it to
/// disk, so the rename in [`rotate_token_in_file`] cannot publish a
/// half-written config. `create_new` fails with `AlreadyExists` when
/// the temp name is taken (the caller retries with another name).
fn create_token_temp(path: &Path, content: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        // create_new on every platform: never follow/truncate a
        // pre-planted temp file. On Windows the fresh file then gets
        // an owner-only DACL (best effort; see below).
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        restrict_file_owner_only(path);
        Ok(())
    }
}

/// Best-effort owner-only DACL for a file holding the token
/// (Windows): replace the DACL with a single allow ACE for the
/// current user and mark it protected (no inherited ACEs). Any
/// failure is ignored — the file was still created with
/// `create_new` inside the user's config dir — because refusing to
/// rotate/init over an ACL quirk would be worse. No-op elsewhere
/// (Unix uses mode 0600 at creation).
#[cfg(not(unix))]
pub(crate) fn restrict_file_owner_only(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows::Win32::Security::{
            AddAccessAllowedAce, GetLengthSid, GetTokenInformation, InitializeAcl, TokenUser, ACL,
            ACL_REVISION, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
            TOKEN_QUERY, TOKEN_USER,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        // SAFETY: every handle/buffer below is owned by this function
        // and freed before return; sizes come from the OS queries.
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return;
            }
            let mut needed: u32 = 0;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
            if needed == 0 {
                let _ = CloseHandle(token);
                return;
            }
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
                needed,
                &mut needed,
            )
            .is_ok();
            let _ = CloseHandle(token);
            if !ok {
                return;
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let sid = user.User.Sid;
            let sid_len = GetLengthSid(sid) as usize;
            // ACL + one ACCESS_ALLOWED_ACE (whose SidStart DWORD is
            // replaced by the SID itself) + the SID.
            let acl_len = std::mem::size_of::<ACL>() + 8 + sid_len;
            let mut acl_buf = vec![0u32; acl_len.div_ceil(4)];
            let acl = acl_buf.as_mut_ptr() as *mut ACL;
            if InitializeAcl(acl, acl_len as u32, ACL_REVISION).is_err() {
                return;
            }
            // GENERIC_ALL.
            if AddAccessAllowedAce(acl, ACL_REVISION, 0x1000_0000, sid).is_err() {
                return;
            }
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let _ = SetNamedSecurityInfoW(
                PCWSTR(wide.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(acl),
                None,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

/// If `body` is an uncommented top-level `token = ...` assignment,
/// return the same line with the value replaced by the new token
/// (leading whitespace and any trailing comment preserved); else `None`.
/// A commented-out line (`# token = ...`) never matches, and neither
/// does any other key (`mytoken`, `port`, ...).
fn replace_token_body(body: &str, new_token: &str) -> Option<String> {
    if body.trim_start().starts_with('#') {
        return None;
    }
    let eq = body.find('=')?;
    if body[..eq].trim() != "token" {
        return None;
    }
    let indent_len = body.len() - body.trim_start().len();
    let indent = &body[..indent_len];
    let value = body[eq + 1..].trim_start();
    // Preserve a trailing comment (or trailing whitespace) after the
    // closing quote of the old value.
    let trailing = match value.chars().next()? {
        '"' | '\'' => {
            let quote = value.chars().next().unwrap();
            // Find the matching close quote, honouring backslash escapes.
            let mut escaped = false;
            let mut close = None;
            for (i, c) in value.char_indices().skip(1) {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == quote {
                    close = Some(i);
                    break;
                }
            }
            &value[close? + quote.len_utf8()..]
        }
        _ => "",
    };
    Some(format!("{indent}token = \"{new_token}\"{trailing}"))
}

/// Replace (or append) the token line in `content`, after validating
/// that the input parses: a malformed file is an error, never a
/// rewrite. The result is validated the same way, so a replacement
/// that did not take (or took in the wrong place) is refused instead
/// of written. Line terminators (`\n`, `\r\n`, or a missing final
/// newline) are preserved per line.
fn replace_token_line(path: &Path, content: &str, new_token: &str) -> Result<String, String> {
    let _: FileConfig = toml::from_str(content)
        .map_err(|e| format!("ERROR: cannot parse config file {}: {e}", path.display()))?;
    let mut replaced = false;
    let mut out = String::with_capacity(content.len() + new_token.len());
    for chunk in content.split_inclusive('\n') {
        // Split the line terminator off so the body can be matched
        // without touching it.
        let (body, term) = match chunk.strip_suffix("\r\n") {
            Some(b) => (b, "\r\n"),
            None => match chunk.strip_suffix('\n') {
                Some(b) => (b, "\n"),
                None => (chunk, ""),
            },
        };
        if !replaced {
            if let Some(new_body) = replace_token_body(body, new_token) {
                out.push_str(&new_body);
                out.push_str(term);
                replaced = true;
                continue;
            }
        }
        out.push_str(chunk);
    }
    if !replaced {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("token = \"{new_token}\"\n"));
    }
    let parsed: FileConfig = toml::from_str(&out).map_err(|e| {
        format!(
            "ERROR: refusing to write {}: replacement did not parse: {e}",
            path.display()
        )
    })?;
    if parsed.token != new_token {
        return Err(format!(
            "ERROR: refusing to write {}: replacement did not take effect",
            path.display()
        ));
    }
    Ok(out)
}

/// Set `[tunnel] enabled` in the config file at `path`, IN PLACE:
/// every other line — settings, comments, formatting — is preserved,
/// and a file with no `[tunnel]` table gets one appended. Handles the
/// `[tunnel]` table, a top-level inline `tunnel = { ... }` table, and
/// dotted `tunnel.enabled` / `tunnel.api_url` keys. The file is first
/// parsed (a malformed file is an error and is left untouched), the
/// result is validated by parsing it back (enabled flag flipped,
/// `api_url` and token unchanged), and the write is atomic with
/// mode 0600, exactly like [`rotate_token_in_file`].
pub fn set_tunnel_enabled_in_file(path: &Path, enabled: bool) -> Result<(), String> {
    let content = read_config_file(path)?;
    let new_content = replace_tunnel_enabled(path, &content, enabled)?;
    atomic_write_config(path, &new_content, "tunnel")
}

/// The section name of a TOML table header line (`[tunnel]`,
/// `[ safety.shell ] # comment`), or `None` for any other line.
fn table_header(body: &str) -> Option<String> {
    let trimmed = body.trim_start();
    if trimmed.starts_with('#') || !trimmed.starts_with('[') || trimmed.starts_with("[[") {
        return None;
    }
    let close = trimmed.find(']')?;
    let name: String = trimmed[1..close]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

/// If `body` is an uncommented `key = ...` assignment for `want`,
/// return (indent, trailing comment) so the caller can rewrite the
/// value while preserving both.
fn assignment_parts<'a>(body: &'a str, want: &str) -> Option<(&'a str, &'a str)> {
    if body.trim_start().starts_with('#') {
        return None;
    }
    let eq = body.find('=')?;
    if body[..eq].trim() != want {
        return None;
    }
    let indent_len = body.len() - body.trim_start().len();
    let trailing = match body[eq + 1..].find('#') {
        Some(i) => &body[eq + 1 + i..],
        None => "",
    };
    Some((&body[..indent_len], trailing))
}

fn replace_tunnel_enabled(path: &Path, content: &str, enabled: bool) -> Result<String, String> {
    let before: FileConfig = toml::from_str(content)
        .map_err(|e| format!("ERROR: cannot parse config file {}: {e}", path.display()))?;

    // Split into (body, terminator) lines, preserving terminators.
    let mut lines: Vec<(String, String)> = Vec::new();
    for chunk in content.split_inclusive('\n') {
        let (body, term) = match chunk.strip_suffix("\r\n") {
            Some(b) => (b, "\r\n"),
            None => match chunk.strip_suffix('\n') {
                Some(b) => (b, "\n"),
                None => (chunk, ""),
            },
        };
        lines.push((body.to_string(), term.to_string()));
    }

    let mut section: Option<String> = None;
    let mut tunnel_header: Option<usize> = None;
    let mut last_dotted_tunnel: Option<usize> = None;
    let mut done = false;
    for (i, line) in lines.iter_mut().enumerate() {
        let body = line.0.clone();
        if let Some(name) = table_header(&body) {
            if name == "tunnel" && tunnel_header.is_none() {
                tunnel_header = Some(i);
            }
            section = Some(name);
            continue;
        }
        match section.as_deref() {
            None => {
                // Top level: dotted key or inline table.
                if let Some((indent, trailing)) = assignment_parts(&body, "tunnel.enabled") {
                    let trailing = if trailing.is_empty() {
                        String::new()
                    } else {
                        format!(" {trailing}")
                    };
                    line.0 = format!("{indent}tunnel.enabled = {enabled}{trailing}");
                    done = true;
                    break;
                }
                if assignment_parts(&body, "tunnel.api_url").is_some() {
                    last_dotted_tunnel = Some(i);
                    continue;
                }
                if let Some((indent, trailing)) = assignment_parts(&body, "tunnel") {
                    if !body.contains('}') {
                        return Err(format!(
                            "ERROR: refusing to rewrite {}: multi-line inline [tunnel] table; set enabled manually",
                            path.display()
                        ));
                    }
                    let trailing = if trailing.is_empty() {
                        String::new()
                    } else {
                        format!(" {trailing}")
                    };
                    let api = match &before.tunnel.api_url {
                        Some(api_url) => format!(
                            ", api_url = \"{}\"",
                            api_url.replace('\\', "\\\\").replace('"', "\\\"")
                        ),
                        None => String::new(),
                    };
                    line.0 = format!("{indent}tunnel = {{ enabled = {enabled}{api} }}{trailing}");
                    done = true;
                    break;
                }
            }
            Some("tunnel") => {
                if let Some((indent, trailing)) = assignment_parts(&body, "enabled") {
                    let trailing = if trailing.is_empty() {
                        String::new()
                    } else {
                        format!(" {trailing}")
                    };
                    line.0 = format!("{indent}enabled = {enabled}{trailing}");
                    done = true;
                    break;
                }
            }
            _ => {}
        }
    }

    if !done {
        if let Some(header) = tunnel_header {
            // [tunnel] exists but has no enabled key: insert one.
            let term = if lines[header].1.is_empty() {
                "\n".to_string()
            } else {
                lines[header].1.clone()
            };
            if lines[header].1.is_empty() {
                lines[header].1 = term.clone();
            }
            lines.insert(header + 1, (format!("enabled = {enabled}"), term));
        } else if let Some(dotted) = last_dotted_tunnel {
            // Dotted tunnel.* keys already created the table; a later
            // [tunnel] header would be a duplicate definition.
            let term = if lines[dotted].1.is_empty() {
                "\n".to_string()
            } else {
                lines[dotted].1.clone()
            };
            if lines[dotted].1.is_empty() {
                lines[dotted].1 = term.clone();
            }
            lines.insert(dotted + 1, (format!("tunnel.enabled = {enabled}"), term));
        } else {
            if let Some(last) = lines.last_mut() {
                if last.1.is_empty() {
                    last.1 = "\n".to_string();
                }
            }
            lines.push(("[tunnel]".to_string(), "\n".to_string()));
            lines.push((format!("enabled = {enabled}"), "\n".to_string()));
        }
    }

    let out: String = lines
        .iter()
        .map(|(body, term)| format!("{body}{term}"))
        .collect();
    let after: FileConfig = toml::from_str(&out).map_err(|e| {
        format!(
            "ERROR: refusing to write {}: replacement did not parse: {e}",
            path.display()
        )
    })?;
    if after.tunnel.enabled != enabled
        || after.tunnel.api_url != before.tunnel.api_url
        || after.token != before.token
    {
        return Err(format!(
            "ERROR: refusing to write {}: replacement did not take effect",
            path.display()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as stdfs;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pcms-config-test-{tag}"));
        let _ = stdfs::remove_dir_all(&dir);
        stdfs::create_dir_all(&dir).unwrap();
        dir
    }

    fn load_toml(dir: &Path, content: &str) -> Result<Config, String> {
        let path = dir.join("conf.toml");
        stdfs::write(&path, content).unwrap();
        load_from(&path, dir, &dir.join("state"), &PathBuf::from("/home/test"))
    }

    #[test]
    fn token_only_gets_all_defaults() {
        let dir = tmp_dir("defaults");
        let cfg = load_toml(&dir, "token = \"sekrit\"\n").unwrap();
        assert_eq!(cfg.token, "sekrit");
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 8765);
        assert!(cfg.allowed_hosts.is_empty());
        assert_eq!(cfg.max_shell_timeout, 600);
        assert_eq!(cfg.max_read_bytes, 50 * 1024 * 1024);
        assert_eq!(cfg.max_write_bytes, 50 * 1024 * 1024);
        assert_eq!(cfg.max_download_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(cfg.max_shell_output_bytes, 1024 * 1024);
        assert_eq!(cfg.max_process_output_bytes, 1024 * 1024);
        assert_eq!(cfg.auth_failure_limit, 20);
        assert_eq!(cfg.max_concurrent_requests, 32);
        assert!(!token_acceptable(""));
        assert!(!token_acceptable(&"x".repeat(MIN_TOKEN_LEN - 1)));
        assert!(token_acceptable(&"x".repeat(MIN_TOKEN_LEN)));
        assert_eq!(cfg.screen_max_edge, 1568);
        assert_eq!(cfg.screen_max_pixels, 1_150_000);
        assert_eq!(cfg.max_list_entries, 10_000);
        assert_eq!(cfg.max_list_depth, 32);
        assert_eq!(cfg.safety.process.max_processes, 32);
        assert_eq!(cfg.safety.process.output_disk_cap_bytes, 10 * 1024 * 1024);
        assert_eq!(cfg.safety.process.ttl_secs, 86_400);
        assert!(!cfg.tunnel.enabled);
        assert_eq!(cfg.tunnel.api_url, None);
        assert!(!cfg.safety.read_only);
        assert!(cfg.safety.tools.allow.is_empty() && cfg.safety.tools.deny.is_empty());
        assert!(cfg.safety.paths.allow.is_empty() && cfg.safety.paths.deny.is_empty());
        assert!(cfg.safety.audit.enabled);
        assert!(!cfg.safety.network.allow_private);
        assert!(cfg.safety.download.allowed_hosts.is_empty());
        assert!(!cfg.safety.kill.allow_untracked);
        assert_eq!(cfg.safety.shell.mode, ShellMode::Allowlist);
        // `hostname` is in both platform default sets; `echo` is not
        // a Windows executable, so it is Unix-default only.
        assert!(cfg
            .safety
            .shell
            .allowed_commands
            .iter()
            .any(|c| c == "hostname"));
        assert!(!cfg
            .safety
            .shell
            .allowed_commands
            .iter()
            .any(|c| c == "curl"));
        assert!(!cfg.safety.shell.allowed_commands.iter().any(|c| c == "sh"));
        assert_eq!(cfg.procs_file(), dir.join("state").join("procs.json"));
        assert_eq!(cfg.log_file(), dir.join("state").join("server.log"));
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn default_allowed_commands_are_platform_native() {
        let windows = default_allowed_commands(true);
        for expected in ["hostname", "whoami", "ping", "findstr", "where", "tasklist"] {
            assert!(windows.contains(&expected), "windows default: {expected}");
        }
        // Unix names and cmd.exe built-ins are not Windows executables;
        // shells/GUI apps/mutating tools stay excluded.
        for excluded in [
            "ls",
            "cat",
            "echo",
            "dir",
            "type",
            "cmd",
            "powershell",
            "notepad",
            "taskkill",
            "robocopy",
            "xcopy",
            "curl",
        ] {
            assert!(!windows.contains(&excluded), "windows default: {excluded}");
        }
        // The Unix set is unchanged.
        let unix = default_allowed_commands(false);
        assert_eq!(unix, DEFAULT_ALLOWED_COMMANDS);
        for expected in ["ls", "cat", "echo", "grep", "hostname", "ping"] {
            assert!(unix.contains(&expected), "unix default: {expected}");
        }
        for excluded in ["cmd", "powershell", "notepad", "curl", "sh"] {
            assert!(!unix.contains(&excluded), "unix default: {excluded}");
        }
    }

    #[test]
    fn allowed_hosts_array_and_comma_string() {
        let dir = tmp_dir("hosts");
        let cfg = load_toml(
            &dir,
            "token = \"t\"\nallowed_hosts = [\"a.example\", \"b.example\"]\n",
        )
        .unwrap();
        assert_eq!(cfg.allowed_hosts, vec!["a.example", "b.example"]);
        // Entries are normalised at load (lowercase, trailing dot off).
        let cfg = load_toml(
            &dir,
            "token = \"t\"\nallowed_hosts = [\"A.Example.:8765\", \"[::1]:8765\"]\n",
        )
        .unwrap();
        assert_eq!(cfg.allowed_hosts, vec!["a.example:8765", "[::1]:8765"]);
        let cfg = load_toml(
            &dir,
            "token = \"t\"\nallowed_hosts = \"a.example, b.example\"\n",
        )
        .unwrap();
        assert_eq!(cfg.allowed_hosts, vec!["a.example", "b.example"]);
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn safety_tables_parse_and_reject_unknown_keys() {
        let dir = tmp_dir("safety");
        let cfg = load_toml(
            &dir,
            "token = \"t\"\n[safety]\nread_only = true\n[safety.network]\nallow_private = true\n[safety.download]\nallowed_hosts = [\"example.com\"]\n[safety.kill]\nallow_untracked = true\n[safety.process]\nmax_processes = 3\noutput_disk_cap_bytes = 12345\nttl_secs = 60\n[safety.tools]\ndeny = [\"shell_exec\"]\n[safety.paths]\ndeny = [\"/etc\"]\n[safety.audit]\nenabled = false\n",
        )
        .unwrap();
        assert!(cfg.safety.read_only);
        assert_eq!(cfg.safety.tools.deny, vec!["shell_exec"]);
        assert_eq!(cfg.safety.paths.deny, vec!["/etc"]);
        assert!(!cfg.safety.audit.enabled);
        assert!(cfg.safety.network.allow_private);
        assert_eq!(cfg.safety.download.allowed_hosts, vec!["example.com"]);
        assert!(cfg.safety.kill.allow_untracked);
        assert_eq!(cfg.safety.process.max_processes, 3);
        assert_eq!(cfg.safety.process.output_disk_cap_bytes, 12345);
        assert_eq!(cfg.safety.process.ttl_secs, 60);
        let err = load_toml(
            &dir,
            "token = \"t\"\n[safety.network]\nallow_privte = true\n",
        )
        .unwrap_err();
        assert!(err.contains("unknown field"), "error: {err}");
        let err = load_toml(
            &dir,
            "token = \"t\"\n[safety.tools]\ndeny = [\"shell_exe\"]\n",
        )
        .unwrap_err();
        assert!(err.contains("unknown tool name"), "error: {err}");
        let err = load_toml(&dir, "token = \"t\"\n[safety.bogus]\nx = 1\n").unwrap_err();
        assert!(err.contains("unknown field"), "error: {err}");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn tunnel_table_parses_and_validates_api_url() {
        let dir = tmp_dir("tunnel");
        let cfg = load_toml(
            &dir,
            "token = \"t\"\n[tunnel]\nenabled = true\napi_url = \"https://relay.example.com\"\n",
        )
        .unwrap();
        assert!(cfg.tunnel.enabled);
        assert_eq!(
            cfg.tunnel.api_url.as_deref(),
            Some("https://relay.example.com")
        );
        // Self-hosted http (e.g. a LAN relay) is allowed.
        let cfg = load_toml(
            &dir,
            "token = \"t\"\n[tunnel]\napi_url = \"http://127.0.0.1:8080\"\n",
        )
        .unwrap();
        assert!(!cfg.tunnel.enabled);
        for bad in [
            "not a url",
            "ftp://relay.example.com",
            "https://user:pass@relay.example.com",
            "https://relay.example.com/?x=1",
            "https://relay.example.com/#frag",
            "https://",
        ] {
            let err = load_toml(
                &dir,
                &format!("token = \"t\"\n[tunnel]\napi_url = \"{bad}\"\n"),
            )
            .unwrap_err();
            assert!(err.contains("tunnel.api_url"), "{bad}: {err}");
        }
        let err = load_toml(&dir, "token = \"t\"\n[tunnel]\nenabeld = true\n").unwrap_err();
        assert!(err.contains("unknown field"), "error: {err}");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn set_tunnel_enabled_preserves_rest_of_file() {
        let dir = tmp_dir("tunnel-set");
        let path = dir.join("conf.toml");
        // No [tunnel] table: one is appended, everything else intact.
        stdfs::write(
            &path,
            "# mine\ntoken = \"sekrit\" # keep\nport = 18765\n\n[safety.shell]\nmode = \"deny\"\n",
        )
        .unwrap();
        set_tunnel_enabled_in_file(&path, true).unwrap();
        let text = stdfs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# mine\ntoken = \"sekrit\" # keep\n"),
            "{text}"
        );
        assert!(text.contains("[safety.shell]\nmode = \"deny\"\n"), "{text}");
        assert!(text.ends_with("[tunnel]\nenabled = true\n"), "{text}");
        let cfg = load_from(
            &path,
            &dir,
            &dir.join("state"),
            &PathBuf::from("/home/test"),
        )
        .unwrap();
        assert!(cfg.tunnel.enabled);
        assert_eq!(cfg.token, "sekrit");

        // Existing [tunnel] with api_url and a comment: only the
        // enabled value flips.
        stdfs::write(
            &path,
            "token = \"sekrit\"\n[tunnel]\nenabled = true # public!\napi_url = \"https://relay.example.com\"\n",
        )
        .unwrap();
        set_tunnel_enabled_in_file(&path, false).unwrap();
        let text = stdfs::read_to_string(&path).unwrap();
        assert!(text.contains("enabled = false # public!"), "{text}");
        assert!(
            text.contains("api_url = \"https://relay.example.com\""),
            "{text}"
        );

        // [tunnel] without enabled: key inserted under the header.
        stdfs::write(
            &path,
            "token = \"sekrit\"\n[tunnel]\napi_url = \"https://relay.example.com\"\n",
        )
        .unwrap();
        set_tunnel_enabled_in_file(&path, true).unwrap();
        let cfg = load_from(
            &path,
            &dir,
            &dir.join("state"),
            &PathBuf::from("/home/test"),
        )
        .unwrap();
        assert!(cfg.tunnel.enabled);
        assert_eq!(
            cfg.tunnel.api_url.as_deref(),
            Some("https://relay.example.com")
        );

        // Inline table and dotted keys keep api_url.
        stdfs::write(
            &path,
            "token = \"sekrit\"\ntunnel = { enabled = false, api_url = \"https://relay.example.com\" }\n",
        )
        .unwrap();
        set_tunnel_enabled_in_file(&path, true).unwrap();
        let cfg = load_from(
            &path,
            &dir,
            &dir.join("state"),
            &PathBuf::from("/home/test"),
        )
        .unwrap();
        assert!(cfg.tunnel.enabled);
        assert_eq!(
            cfg.tunnel.api_url.as_deref(),
            Some("https://relay.example.com")
        );

        stdfs::write(
            &path,
            "token = \"sekrit\"\ntunnel.api_url = \"https://relay.example.com\"\n",
        )
        .unwrap();
        set_tunnel_enabled_in_file(&path, true).unwrap();
        let cfg = load_from(
            &path,
            &dir,
            &dir.join("state"),
            &PathBuf::from("/home/test"),
        )
        .unwrap();
        assert!(cfg.tunnel.enabled);
        assert_eq!(
            cfg.tunnel.api_url.as_deref(),
            Some("https://relay.example.com")
        );

        // An `enabled` key in another table is never touched.
        stdfs::write(
            &path,
            "token = \"sekrit\"\n[safety.audit]\nenabled = true\n",
        )
        .unwrap();
        set_tunnel_enabled_in_file(&path, true).unwrap();
        let text = stdfs::read_to_string(&path).unwrap();
        assert!(text.contains("[safety.audit]\nenabled = true\n"), "{text}");
        assert!(text.ends_with("[tunnel]\nenabled = true\n"), "{text}");

        // Malformed file: error, untouched.
        stdfs::write(&path, "token = [\n").unwrap();
        assert!(set_tunnel_enabled_in_file(&path, true).is_err());
        assert_eq!(stdfs::read_to_string(&path).unwrap(), "token = [\n");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_safety_modes_parse() {
        let dir = tmp_dir("shell-safety");
        let cfg = load_toml(
            &dir,
            "token = \"t\"\n[safety.shell]\nmode = \"unrestricted\"\n",
        )
        .unwrap();
        assert_eq!(cfg.safety.shell.mode, ShellMode::Unrestricted);
        // allowed_commands keeps its default when only mode is set.
        assert!(!cfg.safety.shell.allowed_commands.is_empty());
        // denied_commands defaults to empty (deny nothing).
        assert!(cfg.safety.shell.denied_commands.is_empty());
        let cfg = load_toml(
            &dir,
            "token = \"t\"\n[safety.shell]\nallowed_commands = []\n",
        )
        .unwrap();
        assert_eq!(cfg.safety.shell.mode, ShellMode::Allowlist);
        assert!(cfg.safety.shell.allowed_commands.is_empty());
        let err = load_toml(&dir, "token = \"t\"\n[safety.shell]\nmode = \"bogus\"\n").unwrap_err();
        assert!(err.contains("cannot parse"), "error: {err}");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_key_is_rejected() {
        let dir = tmp_dir("unknown");
        let err = load_toml(&dir, "token = \"t\"\nprt = 9999\n").unwrap_err();
        assert!(err.contains("unknown field"), "error: {err}");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn port_out_of_range_is_rejected() {
        let dir = tmp_dir("port");
        let err = load_toml(&dir, "token = \"t\"\nport = 70000\n").unwrap_err();
        assert!(err.contains("out of range"), "error: {err}");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn config_ranges_validated() {
        let dir = tmp_dir("ranges");
        for (toml, field) in [
            ("port = 0\n", "port"),
            ("host = \"\"\n", "host"),
            ("host = \"a b\"\n", "host"),
            ("max_shell_timeout = 0\n", "max_shell_timeout"),
            ("max_shell_timeout = 86401\n", "max_shell_timeout"),
            ("max_read_bytes = 0\n", "max_read_bytes"),
            ("max_write_bytes = 0\n", "max_write_bytes"),
            ("max_download_bytes = 0\n", "max_download_bytes"),
            ("max_shell_output_bytes = 0\n", "max_shell_output_bytes"),
            (
                "max_process_output_bytes = 999999999\n",
                "max_process_output_bytes",
            ),
            ("screen_max_edge = -1\n", "screen_max_edge"),
            ("screen_max_pixels = -5\n", "screen_max_pixels"),
            ("screen_max_edge = 999999\n", "screen_max_edge"),
            ("auth_failure_limit = 0\n", "auth_failure_limit"),
            ("max_concurrent_requests = 0\n", "max_concurrent_requests"),
            ("allowed_hosts = [\"a:b:c\"]\n", "allowed_hosts"),
            ("allowed_hosts = [\"host:0\"]\n", "allowed_hosts"),
            ("[safety.process]\nmax_processes = 99999\n", "max_processes"),
            ("[safety.process]\nttl_secs = 999999999\n", "ttl_secs"),
        ] {
            let err = load_toml(&dir, &format!("token = \"t\"\n{toml}")).unwrap_err();
            assert!(err.starts_with("ERROR: "), "{toml}: {err}");
            assert!(err.contains(field), "{toml}: {err}");
            assert!(
                err.contains(&dir.join("conf.toml").display().to_string()),
                "{toml}: {err}"
            );
        }
        // Boundary values load fine, including fail-closed zeroes.
        let cfg = load_toml(
            &dir,
            "token = \"t\"\nport = 65535\nmax_shell_timeout = 86400\nscreen_max_edge = 0\nscreen_max_pixels = 0\n[safety.process]\nmax_processes = 0\noutput_disk_cap_bytes = 0\nttl_secs = 0\n",
        )
        .unwrap();
        assert_eq!(cfg.port, 65535);
        assert_eq!(cfg.safety.process.max_processes, 0);
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_all_interfaces_host_is_preserved() {
        // N1 changed only the default; an explicit host in an existing
        // conf.toml keeps binding exactly as configured.
        let dir = tmp_dir("explicit-host");
        let cfg = load_toml(&dir, "token = \"sekrit\"\nhost = \"0.0.0.0\"\n").unwrap();
        assert_eq!(cfg.host, "0.0.0.0");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_type_is_a_friendly_parse_error() {
        let dir = tmp_dir("type");
        let err = load_toml(&dir, "token = \"t\"\nport = \"abc\"\n").unwrap_err();
        assert!(err.contains("cannot parse"), "error: {err}");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_names_path_and_init() {
        let dir = tmp_dir("missing");
        let path = dir.join("conf.toml");
        let err = load_from(
            &path,
            &dir,
            &dir.join("state"),
            &PathBuf::from("/home/test"),
        )
        .unwrap_err();
        assert!(err.contains(&path.display().to_string()), "error: {err}");
        assert!(err.contains("pcms init"), "error: {err}");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn default_template_round_trips_to_defaults() {
        let dir = tmp_dir("template");
        let token = generate_token();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        let cfg = load_toml(&dir, &default_conf_toml(&token)).unwrap();
        assert_eq!(cfg.token, token);
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 8765);
        let _ = stdfs::remove_dir_all(&dir);
    }

    fn rotate_in(dir: &Path, content: &str, new_token: &str) -> Result<String, String> {
        let path = dir.join("conf.toml");
        stdfs::write(&path, content).unwrap();
        rotate_token_in_file(&path, new_token)?;
        Ok(stdfs::read_to_string(&path).unwrap())
    }

    #[test]
    fn rotate_preserves_comments_formatting_and_other_settings() {
        let dir = tmp_dir("rotate-preserve");
        let new = "b".repeat(64);
        let before = "# pcms configuration file.\n# A comment about the token.\ntoken = \"oldtoken\" # keep this comment\n\n# Bind address.\nhost = \"127.0.0.1\"\nport   =   18765\nmax_shell_timeout = 600\n";
        let after = rotate_in(&dir, before, &new).unwrap();
        let expected = format!(
            "# pcms configuration file.\n# A comment about the token.\ntoken = \"{new}\" # keep this comment\n\n# Bind address.\nhost = \"127.0.0.1\"\nport   =   18765\nmax_shell_timeout = 600\n"
        );
        assert_eq!(after, expected);
        let cfg = load_from(
            &dir.join("conf.toml"),
            &dir,
            &dir.join("state"),
            &PathBuf::from("/home/test"),
        )
        .unwrap();
        assert_eq!(cfg.token, new);
        assert_eq!(cfg.port, 18765);
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_appends_token_line_when_missing() {
        let dir = tmp_dir("rotate-append");
        let new = "c".repeat(64);
        let before = "host = \"127.0.0.1\"\nport = 18765\n";
        let after = rotate_in(&dir, before, &new).unwrap();
        assert_eq!(after, format!("{before}token = \"{new}\"\n"));
        let cfg = load_from(
            &dir.join("conf.toml"),
            &dir,
            &dir.join("state"),
            &PathBuf::from("/home/test"),
        )
        .unwrap();
        assert_eq!(cfg.token, new);
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_appends_after_file_without_trailing_newline() {
        let dir = tmp_dir("rotate-no-newline");
        let new = "d".repeat(64);
        let after = rotate_in(&dir, "port = 18765", &new).unwrap();
        assert_eq!(after, format!("port = 18765\ntoken = \"{new}\"\n"));
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_single_quoted_and_indented_line() {
        let dir = tmp_dir("rotate-quoted");
        let new = "e".repeat(64);
        let before = "  token = 'oldtoken'   \nport = 18765\n";
        let after = rotate_in(&dir, before, &new).unwrap();
        assert_eq!(after, format!("  token = \"{new}\"   \nport = 18765\n"));
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_leaves_commented_token_line_alone() {
        let dir = tmp_dir("rotate-commented");
        let new = "f".repeat(64);
        let before = "# token = \"oldtoken\"\nport = 18765\n";
        let after = rotate_in(&dir, before, &new).unwrap();
        assert_eq!(after, format!("{before}token = \"{new}\"\n"));
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_keeps_0600() {
        let dir = tmp_dir("rotate-mode");
        let path = dir.join("conf.toml");
        stdfs::write(&path, "token = \"oldtoken\"\n").unwrap();
        rotate_token_in_file(&path, &"a".repeat(64)).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = stdfs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_malformed_file_untouched() {
        let dir = tmp_dir("rotate-malformed");
        let path = dir.join("conf.toml");
        let before = "token = \"t\"\nport = \"abc\"\n";
        stdfs::write(&path, before).unwrap();
        let err = rotate_token_in_file(&path, &"a".repeat(64)).unwrap_err();
        assert!(err.contains("cannot parse"), "error: {err}");
        assert!(err.contains(&path.display().to_string()), "error: {err}");
        assert_eq!(stdfs::read_to_string(&path).unwrap(), before);
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_missing_file_names_path_and_init() {
        let dir = tmp_dir("rotate-missing");
        let path = dir.join("conf.toml");
        let err = rotate_token_in_file(&path, &"a".repeat(64)).unwrap_err();
        assert!(err.contains(&path.display().to_string()), "error: {err}");
        assert!(err.contains("pcms init"), "error: {err}");
        assert!(!path.exists(), "missing file must not be created");
        let _ = stdfs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_vars_detected_by_prefix_only() {
        let found = legacy_vars_in([
            "REMOTE_PC_MCP_TOKEN".to_string(),
            "REMOTE_PC_MCP_HOME".to_string(),
            "PATH".to_string(),
            "REMOTE_PC_MCP_FUTURE".to_string(),
        ]);
        assert_eq!(found.len(), 3);
        assert!(!found.contains(&"PATH".to_string()));
    }

    #[test]
    fn path_resolution_with_injected_bases() {
        let home = Path::new("/home/tester");
        // Absolute XDG override wins (temp-XDG test harness).
        assert_eq!(
            resolve_config_dir(Some("/tmp/xdg-cfg"), Some(PathBuf::from("/appdata")), home),
            PathBuf::from("/tmp/xdg-cfg/pcms")
        );
        assert_eq!(
            resolve_state_dir(
                Some("/tmp/xdg-state"),
                Some(PathBuf::from("/state")),
                Some(PathBuf::from("/localappdata")),
                home
            ),
            PathBuf::from("/tmp/xdg-state/pcms")
        );
        // Relative / empty XDG is ignored; platform base is used
        // (Windows: %APPDATA% config, %LOCALAPPDATA% state because
        // dirs::state_dir() is None there).
        assert_eq!(
            resolve_config_dir(Some("relative"), Some(PathBuf::from("/appdata")), home),
            PathBuf::from("/appdata/pcms")
        );
        assert_eq!(
            resolve_config_dir(Some(""), Some(PathBuf::from("/appdata")), home),
            PathBuf::from("/appdata/pcms")
        );
        assert_eq!(
            resolve_state_dir(None, None, Some(PathBuf::from("/localappdata")), home),
            PathBuf::from("/localappdata/pcms")
        );
        // Linux platform state dir beats the data-local fallback.
        assert_eq!(
            resolve_state_dir(
                None,
                Some(PathBuf::from("/home/tester/.local/state")),
                Some(PathBuf::from("/home/tester/.local/share")),
                home
            ),
            PathBuf::from("/home/tester/.local/state/pcms")
        );
        // No platform base at all: home-anchored fallbacks.
        assert_eq!(
            resolve_config_dir(None, None, home),
            PathBuf::from("/home/tester/.config/pcms")
        );
        assert_eq!(
            resolve_state_dir(None, None, None, home),
            PathBuf::from("/home/tester/.local/state/pcms")
        );
    }

    #[test]
    fn legacy_config_dir_migration_choice() {
        let home = Path::new("/users/tester");
        let resolved = PathBuf::from("/appdata/pcms");
        let legacy = legacy_config_dir(home);
        assert_eq!(legacy, PathBuf::from("/users/tester/.config/pcms"));
        // New missing, legacy present: keep the legacy install.
        assert_eq!(
            choose_config_dir(resolved.clone(), legacy.clone(), false, true),
            legacy
        );
        // New present: it wins even if legacy also exists.
        assert_eq!(
            choose_config_dir(resolved.clone(), legacy.clone(), true, true),
            resolved
        );
        // Neither present (fresh init): the new location.
        assert_eq!(
            choose_config_dir(resolved.clone(), legacy.clone(), false, false),
            resolved
        );
        // Same dir (Linux default): unchanged either way.
        assert_eq!(
            choose_config_dir(legacy.clone(), legacy.clone(), false, true),
            legacy
        );
    }
}
