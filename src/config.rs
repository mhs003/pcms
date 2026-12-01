//! Configuration: environment variables, optionally read from `<app dir>/.env`.
//!
//! Mirrors the Python original (`load_dotenv` on the explicit path
//! `<app dir>/.env`, exported environment wins over `.env`, missing `.env`
//! silently ignored). The `.env` file is parsed, never sourced — same
//! semantics as `run.sh`'s `env_get`: last matching line wins, one leading
//! and one trailing quote (double, then single) stripped, inline comments
//! NOT stripped, values keep everything after the first `=`.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;

/// Exact message printed (to stderr) when no token is configured.
/// Must match the Python original verbatim.
pub const TOKEN_MISSING_MSG: &str =
    "ERROR: REMOTE_PC_MCP_TOKEN not set. Copy .env.example → .env and fill it in.";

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
    /// App directory: `$REMOTE_PC_MCP_HOME` when set and non-empty, else cwd.
    pub app_dir: PathBuf,
    /// User's home directory, used for redaction.
    pub home_dir: PathBuf,
}

impl Config {
    pub fn state_dir(&self) -> PathBuf {
        self.app_dir.join(".state")
    }

    pub fn procs_file(&self) -> PathBuf {
        self.state_dir().join("procs.json")
    }

    pub fn log_file(&self) -> PathBuf {
        self.app_dir.join("server.log")
    }
}

/// Parse `.env`-style content: `KEY=value` lines. Blank lines and `#`
/// comments are skipped. Mirrors `run.sh` `env_get`: last occurrence wins,
/// one trailing `\r` stripped, one leading and one trailing double-quote
/// stripped, then one leading and one trailing single-quote stripped.
pub fn parse_dotenv(content: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for raw_line in content.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let line = line.trim_start();
        let Some(eq) = line.find('=') else { continue };
        let key = line[..eq].trim();
        if key.is_empty() {
            continue;
        }
        let mut value = line[eq + 1..].to_string();
        // Strip one leading/trailing double-quote, then one leading/trailing single-quote.
        value = strip_one_pair(&value, '"');
        value = strip_one_pair(&value, '\'');
        out.insert(key.to_string(), value);
    }
    out
}

fn strip_one_pair(value: &str, quote: char) -> String {
    let mut v = value;
    if v.starts_with(quote) {
        v = &v[1..];
    }
    if v.ends_with(quote) && !v.is_empty() {
        v = &v[..v.len() - quote.len_utf8()];
    }
    v.to_string()
}

/// Load the `.env` file from the app dir, if it exists. Missing file → empty map.
fn load_dotenv_file(app_dir: &std::path::Path) -> HashMap<String, String> {
    match fs::read_to_string(app_dir.join(".env")) {
        Ok(content) => parse_dotenv(&content),
        Err(_) => HashMap::new(),
    }
}

fn parse_u64(var: &str, value: &str) -> Result<u64, String> {
    value
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("ERROR: {var} is not a valid integer: {value:?}"))
}

fn parse_i64(var: &str, value: &str) -> Result<i64, String> {
    value
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("ERROR: {var} is not a valid integer: {value:?}"))
}

/// Load configuration.
///
/// Resolution per variable: exported environment (when present, even if
/// empty — matching Python `load_dotenv` no-override semantics) wins over
/// `.env`, which wins over the built-in default.
///
/// DECISION (spec §13 item 4): the Python original crashes startup with an
/// uncaught `ValueError` traceback on a non-numeric value. This port instead
/// fails fast with `ERROR: <VAR> is not a valid integer: <value>` on stderr
/// and exit code 1 — a deliberate, friendlier replacement, recorded here.
pub fn load() -> Result<Config, String> {
    let app_dir = match env::var("REMOTE_PC_MCP_HOME") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => env::current_dir()
            .map_err(|e| format!("ERROR: cannot determine working directory: {e}"))?,
    };
    let dotenv = load_dotenv_file(&app_dir);

    // Lookup helper: env wins, then .env, then default.
    let get = |key: &str| -> Option<String> {
        match env::var(key) {
            Ok(v) => Some(v),
            Err(_) => dotenv.get(key).cloned(),
        }
    };
    let get_or =
        |key: &str, default: &str| -> String { get(key).unwrap_or_else(|| default.to_string()) };

    let token = get_or("REMOTE_PC_MCP_TOKEN", "");
    let host = get_or("REMOTE_PC_MCP_HOST", "0.0.0.0");
    let port_raw = get_or("REMOTE_PC_MCP_PORT", "8765");
    let port = parse_u64("REMOTE_PC_MCP_PORT", &port_raw)? as u16;
    // Port range: Python does no range validation; a value > 65535 would
    // fail at bind time. Truncating via `as u16` would silently change the
    // port, so reject out-of-range values explicitly instead.
    if port_raw
        .trim()
        .parse::<u64>()
        .map(|v| v > 65535)
        .unwrap_or(false)
    {
        return Err(format!(
            "ERROR: REMOTE_PC_MCP_PORT out of range: {port_raw:?}"
        ));
    }
    let allowed_hosts: Vec<String> = get_or("REMOTE_PC_MCP_ALLOWED_HOSTS", "")
        .split(',')
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .collect();
    let max_shell_timeout = parse_u64(
        "REMOTE_PC_MCP_MAX_SHELL_TIMEOUT",
        &get_or("REMOTE_PC_MCP_MAX_SHELL_TIMEOUT", "600"),
    )?;
    let max_read_bytes = parse_u64(
        "REMOTE_PC_MCP_MAX_READ_BYTES",
        &get_or(
            "REMOTE_PC_MCP_MAX_READ_BYTES",
            &(50 * 1024 * 1024).to_string(),
        ),
    )?;
    let max_write_bytes = parse_u64(
        "REMOTE_PC_MCP_MAX_WRITE_BYTES",
        &get_or(
            "REMOTE_PC_MCP_MAX_WRITE_BYTES",
            &(50 * 1024 * 1024).to_string(),
        ),
    )?;
    let max_download_bytes = parse_u64(
        "REMOTE_PC_MCP_MAX_DOWNLOAD_BYTES",
        &get_or(
            "REMOTE_PC_MCP_MAX_DOWNLOAD_BYTES",
            &(2u64 * 1024 * 1024 * 1024).to_string(),
        ),
    )?;
    let screen_max_edge = parse_i64(
        "REMOTE_PC_MCP_SCREEN_MAX_EDGE",
        &get_or("REMOTE_PC_MCP_SCREEN_MAX_EDGE", "1568"),
    )?;
    let screen_max_pixels = parse_i64(
        "REMOTE_PC_MCP_SCREEN_MAX_PIXELS",
        &get_or("REMOTE_PC_MCP_SCREEN_MAX_PIXELS", "1150000"),
    )?;
    let home_dir = env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("~"));

    Ok(Config {
        token,
        host,
        port,
        allowed_hosts,
        max_shell_timeout,
        max_read_bytes,
        max_write_bytes,
        max_download_bytes,
        screen_max_edge,
        screen_max_pixels,
        app_dir,
        home_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_last_wins_and_quotes_stripped() {
        let m = parse_dotenv("A=one\nA=\"two\"\nB='three'\nC=val # comment\nD=x=y\n");
        assert_eq!(m["A"], "two");
        assert_eq!(m["B"], "three");
        assert_eq!(m["C"], "val # comment");
        assert_eq!(m["D"], "x=y");
    }

    #[test]
    fn dotenv_export_prefix_and_comments() {
        let m = parse_dotenv("  export FOO=bar\n# comment\n\nEMPTY=\n");
        assert_eq!(m["FOO"], "bar");
        assert_eq!(m["EMPTY"], "");
    }

    #[test]
    fn dotenv_mismatched_quotes_stripped_like_env_get() {
        // env_get strips a leading " even if the value ends with '.
        let m = parse_dotenv("K=\"v'\n");
        assert_eq!(m["K"], "v");
    }

    #[test]
    fn invalid_numeric_is_friendly_error() {
        assert!(parse_u64("REMOTE_PC_MCP_PORT", "abc").is_err());
        assert!(parse_u64("REMOTE_PC_MCP_PORT", "8765").is_ok());
    }
}
