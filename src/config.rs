//! Configuration: a TOML file, the single source of truth.
//!
//! The file lives at `$XDG_CONFIG_HOME/pcms/conf.toml`, or
//! `~/.config/pcms/conf.toml` when `XDG_CONFIG_HOME` is unset (a relative
//! `XDG_CONFIG_HOME` is ignored, per the XDG spec). It holds everything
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
//! lives separately, under `$XDG_STATE_HOME/pcms/` (else
//! `~/.local/state/pcms/`); see [`Config::state_dir`].

use serde::Deserialize;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Prefix of the legacy environment variables. They are no longer read;
/// their presence only triggers the one-line ignore note.
pub const LEGACY_ENV_PREFIX: &str = "REMOTE_PC_MCP_";

/// File name of the configuration file inside the config dir.
pub const CONFIG_FILE_NAME: &str = "conf.toml";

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
    pub screen_max_edge: i64,
    pub screen_max_pixels: i64,
    /// Directory holding `conf.toml` (`$XDG_CONFIG_HOME/pcms` or
    /// `~/.config/pcms`).
    pub config_dir: PathBuf,
    /// Directory holding runtime state (`$XDG_STATE_HOME/pcms` or
    /// `~/.local/state/pcms`).
    pub state_dir: PathBuf,
    /// User's home directory, used for redaction.
    pub home_dir: PathBuf,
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
}

/// The user's home directory (`HOME`, else `USERPROFILE` on Windows).
/// An error here is fatal: both XDG fallbacks are anchored at home.
pub fn home_dir() -> Result<PathBuf, String> {
    for var in ["HOME", "USERPROFILE"] {
        if let Ok(v) = env::var(var) {
            if !v.is_empty() {
                return Ok(PathBuf::from(v));
            }
        }
    }
    Err("ERROR: cannot determine home directory: HOME is not set".to_string())
}

/// Resolve an XDG base dir: `$VAR/pcms` when `$VAR` is set, non-empty and
/// absolute; otherwise `<home>/<fallback>/pcms`.
fn xdg_dir(var: &str, fallback: &str, home: &Path) -> PathBuf {
    if let Ok(v) = env::var(var) {
        let p = PathBuf::from(&v);
        if !v.is_empty() && p.is_absolute() {
            return p.join("pcms");
        }
    }
    home.join(fallback).join("pcms")
}

/// Directory holding `conf.toml`.
pub fn config_dir(home: &Path) -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config", home)
}

/// Directory holding runtime state.
pub fn state_dir(home: &Path) -> PathBuf {
    xdg_dir("XDG_STATE_HOME", ".local/state", home)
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
    format!(
        r#"# pcms configuration file.
# Location: $XDG_CONFIG_HOME/pcms/conf.toml, or ~/.config/pcms/conf.toml.
# This file is the only source of settings: environment variables are
# ignored. Restart the server (or run `pcms restart`) after changing it.
# Unknown keys are rejected: a typo fails startup with a clear error.

# Required: bearer token clients must present. Keep it secret.
# Generate a fresh one with: openssl rand -hex 32
token = "{token}"

# Bind address. 0.0.0.0 = all interfaces; set a Tailscale/LAN IP to restrict reach.
# host = "0.0.0.0"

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

# Screenshot size limits (pixels). 0 disables that limit.
# screen_max_edge = 1568
# screen_max_pixels = 1150000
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
    "0.0.0.0".to_string()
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

fn default_screen_max_edge() -> i64 {
    1568
}

fn default_screen_max_pixels() -> i64 {
    1_150_000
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
    #[serde(default = "default_screen_max_edge")]
    screen_max_edge: i64,
    #[serde(default = "default_screen_max_pixels")]
    screen_max_pixels: i64,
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
    // Port range: TOML gives us an integer, but a value > 65535 would
    // fail at bind time. Truncating via `as u16` would silently change
    // the port, so reject out-of-range values explicitly instead.
    if file.port > 65535 {
        return Err(format!(
            "ERROR: port out of range in {}: {} (must be 0-65535)",
            path.display(),
            file.port
        ));
    }
    Ok(Config {
        token: file.token,
        host: file.host,
        port: file.port as u16,
        allowed_hosts: file.allowed_hosts,
        max_shell_timeout: file.max_shell_timeout,
        max_read_bytes: file.max_read_bytes,
        max_write_bytes: file.max_write_bytes,
        max_download_bytes: file.max_download_bytes,
        screen_max_edge: file.screen_max_edge,
        screen_max_pixels: file.screen_max_pixels,
        config_dir: cfg_dir.to_path_buf(),
        state_dir: st_dir.to_path_buf(),
        home_dir: home.to_path_buf(),
    })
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
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 8765);
        assert!(cfg.allowed_hosts.is_empty());
        assert_eq!(cfg.max_shell_timeout, 600);
        assert_eq!(cfg.max_read_bytes, 50 * 1024 * 1024);
        assert_eq!(cfg.max_write_bytes, 50 * 1024 * 1024);
        assert_eq!(cfg.max_download_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(cfg.screen_max_edge, 1568);
        assert_eq!(cfg.screen_max_pixels, 1_150_000);
        assert_eq!(cfg.procs_file(), dir.join("state").join("procs.json"));
        assert_eq!(cfg.log_file(), dir.join("state").join("server.log"));
        let _ = stdfs::remove_dir_all(&dir);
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
        let cfg = load_toml(
            &dir,
            "token = \"t\"\nallowed_hosts = \"a.example, b.example\"\n",
        )
        .unwrap();
        assert_eq!(cfg.allowed_hosts, vec!["a.example", "b.example"]);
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
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 8765);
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
}
