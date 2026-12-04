//! Shared harness for the hardcore test targets (`garbage`, `stress`).
//!
//! Two flavours:
//! - [`make_state`]: an in-process `AppState` rooted in a fresh temp
//!   dir, for `handle_raw` / dispatch tests that need no listener.
//! - [`Server`]: the real binary on a free loopback port with fresh
//!   temp XDG homes (the same pattern as `tests/integration.rs`,
//!   duplicated minimally so that file stays untouched).
//!
//! Safety: everything lives under `std::env::temp_dir()` scratch dirs
//! created here; the production port is never touched; spawned
//! servers are terminated on drop.

#![allow(dead_code)]

use pcms::config::Config;
use pcms::redact::Redactor;
use pcms::server::AppState;
use reqwest::Client;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn unique_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcms-hard-{}-{n}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Throwaway test token (not a secret): pid + counter + clock, hex.
pub fn random_token() -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{:016x}{:016x}",
        (std::process::id() as u128) ^ nanos,
        nanos.rotate_left(17) ^ (n as u128).wrapping_mul(0x9e37_79b9_7f4a_7c15)
    )
}

/// In-process state rooted at a fresh scratch dir. Returns the state
/// and the scratch root (config = `<root>/config`, state =
/// `<root>/state`, home = `<root>/home`). Default safety posture
/// (shell allowlist, audit on) — exactly what production defaults to.
pub fn make_state(tag: &str) -> (AppState, PathBuf) {
    let root = unique_dir(tag);
    let config_dir = root.join("config");
    let state_dir = root.join("state");
    let home_dir = root.join("home");
    for d in [&config_dir, &state_dir, &home_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    let token = random_token();
    let config = Config {
        token: token.clone(),
        host: "127.0.0.1".to_string(),
        port: 18765,
        allowed_hosts: vec![],
        max_shell_timeout: 10,
        max_read_bytes: 1024 * 1024,
        max_write_bytes: 1024 * 1024,
        max_download_bytes: 2 * 1024 * 1024,
        max_shell_output_bytes: 1024 * 1024,
        max_process_output_bytes: 1024 * 1024,
        auth_failure_limit: 20,
        max_concurrent_requests: 32,
        screen_max_edge: 1568,
        screen_max_pixels: 1_150_000,
        max_list_entries: 10_000,
        max_list_depth: 32,
        safety: Default::default(),
        tunnel: Default::default(),
        config_dir: config_dir.clone(),
        state_dir: state_dir.clone(),
        home_dir: home_dir.clone(),
    };
    let redactor = Redactor::new(
        home_dir.to_str().unwrap(),
        state_dir.to_str().unwrap(),
        &token,
    );
    let state = AppState::new(Arc::new(config), Arc::new(redactor));
    (state, root)
}

/// A running real-binary server under test. `Drop` terminates it
/// (SIGTERM, then SIGKILL) and removes its temp XDG homes.
pub struct Server {
    child: Option<Child>,
    pub port: u16,
    pub token: String,
    pub config_home: PathBuf,
    pub state_home: PathBuf,
    pub state_dir: PathBuf,
    pub config_dir: PathBuf,
    stderr_path: PathBuf,
}

impl Server {
    /// Spawn with default safety (shell allowlist) plus raw extra
    /// TOML lines appended after the base settings.
    pub fn spawn_raw(extra_toml: &[&str]) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let token = random_token();
        let config_home = unique_dir("xdg-config");
        let state_home = unique_dir("xdg-state");
        let config_dir = config_home.join("pcms");
        let state_dir = state_home.join("pcms");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let mut conf = format!(
            "token = \"{token}\"\nhost = \"127.0.0.1\"\nport = {port}\nmax_read_bytes = {}\nmax_write_bytes = {}\nmax_shell_timeout = 10\n",
            1024 * 1024,
            1024 * 1024,
        );
        for line in extra_toml {
            conf.push_str(line);
            conf.push('\n');
        }
        std::fs::write(config_dir.join("conf.toml"), conf).unwrap();
        let stderr_path = state_home.join("test-stderr.log");
        let stderr_file = std::fs::File::create(&stderr_path).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pcms"));
        cmd.arg("serve").current_dir(&state_dir);
        cmd.env("XDG_CONFIG_HOME", &config_home);
        cmd.env("XDG_STATE_HOME", &state_home);
        for var in [
            "REMOTE_PC_MCP_TOKEN",
            "REMOTE_PC_MCP_HOST",
            "REMOTE_PC_MCP_PORT",
            "REMOTE_PC_MCP_ALLOWED_HOSTS",
            "REMOTE_PC_MCP_MAX_SHELL_TIMEOUT",
            "REMOTE_PC_MCP_MAX_READ_BYTES",
            "REMOTE_PC_MCP_MAX_WRITE_BYTES",
            "REMOTE_PC_MCP_MAX_DOWNLOAD_BYTES",
            "REMOTE_PC_MCP_SCREEN_MAX_EDGE",
            "REMOTE_PC_MCP_SCREEN_MAX_PIXELS",
            "REMOTE_PC_MCP_HOME",
            "REMOTE_PC_MCP_VENV",
            "REMOTE_PC_MCP_PYTHON",
        ] {
            cmd.env_remove(var);
        }
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn pcms serve");
        Self {
            child: Some(child),
            port,
            token,
            config_home,
            state_home,
            state_dir,
            config_dir,
            stderr_path,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    pub fn client(&self) -> Client {
        Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap()
    }

    pub async fn wait_health(&mut self) {
        let client = self.client();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    let tail = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
                    panic!(
                        "server exited ({status}) before health on port {}: {tail}",
                        self.port
                    );
                }
            }
            if let Ok(resp) = client.get(self.url("/health")).send().await {
                if resp.status().is_success() {
                    return;
                }
            }
            if Instant::now() > deadline {
                let tail = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
                panic!("no /health on port {} after 30 s: {tail}", self.port);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn mcp_raw(&self, body: Value, auth: Option<&str>) -> (reqwest::StatusCode, Value) {
        let mut req = self
            .client()
            .post(self.url("/mcp"))
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .json(&body);
        if let Some(token) = auth {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        let resp = req.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if text.is_empty() {
            return (status, Value::Null);
        }
        (
            status,
            serde_json::from_str(&text)
                .unwrap_or_else(|_| panic!("non-JSON MCP response ({status}): {text}")),
        )
    }

    /// One JSON-RPC `tools/call` with the correct token; returns the
    /// full response body (result or error).
    pub async fn call_raw(&self, name: &str, args: Value) -> (reqwest::StatusCode, Value) {
        self.mcp_raw(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": args},
            }),
            Some(&self.token.clone()),
        )
        .await
    }

    fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
            #[cfg(not(unix))]
            {
                let _ = child.kill();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if Instant::now() > deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(_) => break,
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.terminate();
        let _ = std::fs::remove_dir_all(&self.config_home);
        let _ = std::fs::remove_dir_all(&self.state_home);
    }
}
