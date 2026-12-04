//! Black-box integration tests against the REAL release binary
//! (`target/release/pcms`, via `CARGO_BIN_EXE_pcms`).
//!
//! Every test spawns its own server on a free loopback port with a fresh
//! random token, lowered caps (`max_read_bytes` / `max_write_bytes` =
//! 1 MiB, `max_shell_timeout` = 10 s, so the limit tests run fast), and
//! fresh temp `XDG_CONFIG_HOME` / `XDG_STATE_HOME` dirs holding a
//! generated `conf.toml` — so no state leaks between tests, tests can run
//! in parallel, and no test ever touches the real `~/.config` or
//! `~/.local/state`. Legacy `REMOTE_PC_MCP_*` variables are stripped from
//! every spawned server's environment. The production port 8765 is never
//! touched.
//!
//! Tests that need a real desktop tool or a real X display are skipped
//! when the host does not have one (the skip is a host-capability gate,
//! not a weakened assertion): `take_screenshot` asserts the exact
//! "No screenshot tool found" error only when no capture tool exists on
//! `PATH`, and the input tests only assert behaviour that does not need a
//! display (validation errors, empty text, out-of-range coordinates).

use reqwest::Client;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pcms")
}

fn unique_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcms-it-{}-{n}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn random_token() -> String {
    let mut buf = [0u8; 16];
    let mut f = std::fs::File::open("/dev/urandom").unwrap();
    f.read_exact(&mut buf).unwrap();
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A running server under test. `Drop` terminates it (SIGTERM, then
/// SIGKILL) so a failed test cannot leak a server.
struct Server {
    child: Option<Child>,
    port: u16,
    token: String,
    /// Temp XDG_CONFIG_HOME root for this server.
    config_home: PathBuf,
    /// Temp XDG_STATE_HOME root for this server.
    state_home: PathBuf,
    /// `$XDG_STATE_HOME/pcms` (holds run state).
    state_dir: PathBuf,
    /// `$XDG_CONFIG_HOME/pcms` (holds conf.toml).
    config_dir: PathBuf,
    stderr_path: PathBuf,
}

impl Server {
    /// Spawn with `[safety.shell] mode = "unrestricted"` appended: most
    /// existing tests exercise full shell syntax (pipes, `sleep`, ...).
    /// Safety-specific tests use `spawn_raw` for the default allowlist.
    /// Note `extra_toml` table ordering: the shell table is appended
    /// last, so `extra_toml` may contain scalars and other tables but
    /// must not itself define `[safety.shell]`.
    fn spawn(extra_toml: &[&str]) -> Self {
        let mut lines: Vec<&str> = extra_toml.to_vec();
        lines.push("[safety.shell]");
        lines.push("mode = \"unrestricted\"");
        Self::spawn_raw(&lines)
    }

    /// Spawn a server on a free loopback port with a generated `conf.toml`
    /// in a fresh temp XDG config/state home. `extra_toml` adds raw TOML
    /// lines (e.g. `allowed_hosts = ["..."]`) after the base settings.
    fn spawn_raw(extra_toml: &[&str]) -> Self {
        let port = free_port();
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
        let mut s = Self {
            child: None,
            port,
            token,
            config_home,
            state_home,
            state_dir,
            config_dir,
            stderr_path: PathBuf::new(),
        };
        s.start_child();
        s
    }

    fn start_child(&mut self) {
        let stderr_path = self.state_home.join("test-stderr.log");
        let stderr_file = std::fs::File::create(&stderr_path).unwrap();
        let mut cmd = Command::new(bin());
        cmd.arg("serve").current_dir(&self.state_dir);
        // Point the server at this test's temp XDG homes, and strip every
        // legacy variable so a polluted test-runner environment can never
        // leak into the server under test.
        cmd.env("XDG_CONFIG_HOME", &self.config_home);
        cmd.env("XDG_STATE_HOME", &self.state_home);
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
        self.child = Some(child);
        self.stderr_path = stderr_path;
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    fn client(&self) -> Client {
        Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap()
    }

    /// Poll /health until 200 (up to 30 s); fail fast if the child exits,
    /// showing the child's stderr tail for diagnosis.
    async fn wait_health(&mut self) {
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

    async fn mcp_raw(&self, body: Value, auth: Option<&str>) -> (reqwest::StatusCode, Value) {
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
    /// `result` object.
    async fn call(&self, name: &str, args: Value) -> Value {
        let (status, body) = self
            .mcp_raw(
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": name, "arguments": args},
                }),
                Some(&self.token),
            )
            .await;
        assert_eq!(status, reqwest::StatusCode::OK, "tools/call {name}: {body}");
        assert!(
            body.get("error").is_none(),
            "tools/call {name} was a JSON-RPC error: {body}"
        );
        body["result"].clone()
    }

    /// Stop (SIGTERM, 5 s grace, then SIGKILL) and start again with the
    /// same port/token/home, waiting for health.
    async fn restart(&mut self) {
        self.terminate();
        self.start_child();
        self.wait_health().await;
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

/// The `structuredContent` of a tool result.
fn sc(result: &Value) -> &Value {
    &result["structuredContent"]
}

/// True iff any process (other than this test process) has `needle` in its
/// /proc cmdline.
fn any_process_cmdline_contains(needle: &str) -> bool {
    let me = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == me {
            continue;
        }
        if let Ok(cmdline) = std::fs::read_to_string(format!("/proc/{pid}/cmdline")) {
            if cmdline.contains(needle) {
                return true;
            }
        }
    }
    false
}

/// Minimal HTTP file server for the download tests: /small → 11 bytes,
/// /big → 2000 bytes, /redirect → 302 to /small, anything else → 404.
struct FileServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FileServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        let mut buf = [0u8; 4096];
                        let mut req = Vec::new();
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    req.extend_from_slice(&buf[..n]);
                                    if req.windows(4).any(|w| w == b"\r\n\r\n") || req.len() > 8192
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                        let text = String::from_utf8_lossy(&req);
                        let path = text.split_whitespace().nth(1).unwrap_or("/");
                        let (status, body, extra): (&str, Vec<u8>, &str) = match path {
                            "/small" => ("200 OK", b"hello world".to_vec(), ""),
                            "/big" => ("200 OK", vec![b'x'; 2000], ""),
                            "/redirect" => ("302 Found", Vec::new(), "Location: /small\r\n"),
                            _ => ("404 Not Found", Vec::new(), ""),
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for FileServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test]
async fn health_ok_without_auth() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let resp = s.client().get(s.url("/health")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["server"], "pcms");
    assert_eq!(body["version"], pcms::VERSION);
}

#[tokio::test]
async fn auth_missing_wrong_and_basic_are_401() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}},
    });
    for auth in [None, Some("wrong-token"), Some("Basic whatever")] {
        // "Basic whatever" needs the scheme word, not a Bearer token.
        let (status, body) = if auth == Some("Basic whatever") {
            let resp = s
                .client()
                .post(s.url("/mcp"))
                .header("Accept", "application/json, text/event-stream")
                .header("Content-Type", "application/json")
                .header("Authorization", "Basic whatever")
                .json(&init)
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            (status, serde_json::from_str::<Value>(&text).unwrap())
        } else {
            s.mcp_raw(init.clone(), auth).await
        };
        assert_eq!(status, 401, "auth {auth:?} should be 401, got {body}");
        assert_eq!(body["error"], "Unauthorized");
    }
    // Correct token is not 401.
    let (status, _) = s.mcp_raw(init, Some(&s.token.clone())).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn host_header_foreign_allowed_by_default() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let resp = s
        .client()
        .post(s.url("/mcp"))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", s.token))
        .header("Host", "remote-pc.example.ts.net:8765")
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}},
        }))
        .send()
        .await
        .unwrap();
    assert_ne!(resp.status(), 400);
    assert_ne!(resp.status(), 401);
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn host_header_allowlist_enforced_when_set() {
    let mut s = Server::spawn(&["allowed_hosts = [\"my-host.example.ts.net\"]"]);
    s.wait_health().await;
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}},
    });
    let call_with_host = |host: &str| {
        let s = &s;
        let init = init.clone();
        let host = host.to_string();
        async move {
            let resp = s
                .client()
                .post(s.url("/mcp"))
                .header("Accept", "application/json, text/event-stream")
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {}", s.token))
                .header("Host", host)
                .json(&init)
                .send()
                .await
                .unwrap();
            resp.status()
        }
    };
    assert_eq!(
        call_with_host("evil.example:8765").await,
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        call_with_host("my-host.example.ts.net:8765").await,
        reqwest::StatusCode::OK
    );
}

#[tokio::test]
async fn tools_list_returns_all_twenty_four() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let (status, body) = s
        .mcp_raw(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}},
            }),
            Some(&s.token.clone()),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(body["result"]["serverInfo"]["name"], "pcms");
    let (status, body) = s
        .mcp_raw(
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            Some(&s.token.clone()),
        )
        .await;
    assert_eq!(status, 200);
    let tools = body["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 24);
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "shell_exec",
            "read_file",
            "write_file",
            "list_directory",
            "system_info",
            "start_process",
            "get_process_output",
            "kill_process",
            "download_file",
            "take_screenshot",
            "click",
            "move_mouse",
            "type_text",
            "press_key",
            "scroll",
            "search_files",
            "edit_file",
            "file_stat",
            "copy_file",
            "move_file",
            "delete_file",
            "list_processes",
            "get_agent_skills",
            "disk_usage",
        ]
    );
}

#[tokio::test]
async fn get_agent_skills_returns_current_skill_without_token() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s.call("get_agent_skills", json!({})).await;
    let bundle = sc(&r);
    assert_eq!(bundle["format"], "agent-skills", "{r}");
    assert_eq!(bundle["skills"][0]["name"], "pcms", "{r}");
    assert_eq!(bundle["skills"][0]["path"], "pcms/SKILL.md", "{r}");
    let content = bundle["skills"][0]["content"].as_str().unwrap();
    assert!(
        content.starts_with("---\nname: pcms\ndescription: "),
        "{content}"
    );
    assert!(content.contains("## Current machine"), "{content}");
    assert!(content.contains("## Configuration"), "{content}");
    assert!(content.contains("## CLI"), "{content}");
    assert!(content.contains("Shell mode: `unrestricted`"), "{content}");
    assert!(!content.contains(&s.token), "skill leaked the token");
}

#[tokio::test]
async fn shell_exec_echo_and_unknown_command() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s.call("shell_exec", json!({"command": "echo hello"})).await;
    assert_eq!(sc(&r)["exit_code"], 0);
    assert!(sc(&r)["stdout"].as_str().unwrap().contains("hello"));
    assert_eq!(sc(&r)["timed_out"], false);
    let r = s
        .call(
            "shell_exec",
            json!({"command": "nonexistent_command_xyzzy"}),
        )
        .await;
    assert_ne!(sc(&r)["exit_code"], 0);
    assert_eq!(sc(&r)["timed_out"], false);
}

#[tokio::test]
async fn shell_exec_timeout_discards_output_and_kills_tree() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let dir = unique_dir("tree-kill");
    let marker = dir.join("marker");
    let started = Instant::now();
    let r = s
        .call(
            "shell_exec",
            json!({"command": format!("(sleep 3; touch {}) & sleep 60", marker.display()), "timeout": 1}),
        )
        .await;
    assert_eq!(sc(&r)["timed_out"], true);
    assert_eq!(sc(&r)["exit_code"], -1);
    assert_eq!(sc(&r)["stdout"], "");
    assert_eq!(sc(&r)["stderr"], "Timed out");
    assert!(started.elapsed() < Duration::from_secs(10));
    // The backgrounded subshell would have touched the marker at ~3 s if
    // it had survived the tree kill.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        !marker.exists(),
        "background child survived the timeout tree-kill"
    );
    assert!(
        !any_process_cmdline_contains("sleep 60"),
        "sleep 60 survived the timeout tree-kill"
    );
}

#[tokio::test]
async fn shell_exec_timeout_cap() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let started = Instant::now();
    let r = s
        .call(
            "shell_exec",
            json!({"command": "sleep 30", "timeout": 9999}),
        )
        .await;
    // Capped at MAX_SHELL_TIMEOUT=10 (test config), so this must time out
    // in well under 20 s.
    assert_eq!(sc(&r)["timed_out"], true);
    assert!(started.elapsed() < Duration::from_secs(20));
}

#[tokio::test]
async fn shell_exec_bad_working_dir_is_error_result() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s
        .call(
            "shell_exec",
            json!({"command": "echo hi", "working_dir": "/definitely/not/here/xyzzy"}),
        )
        .await;
    // Protocol-level distinction (spec §5.1/§13 item 25): NOT a
    // {"error": ...} dict result — an isError result instead.
    assert_eq!(r["isError"], true);
    let err = sc(&r)["error"].as_str().unwrap();
    assert!(
        err.contains("FileNotFoundError") || err.contains("No such file"),
        "unexpected error text: {err}"
    );
}

#[tokio::test]
async fn read_write_roundtrip_and_size() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let dir = unique_dir("roundtrip");
    let path = dir.join("hello.txt");
    let r = s
        .call(
            "write_file",
            json!({"path": path.to_string_lossy(), "content": "hello, file!"}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true);
    assert_eq!(sc(&r)["size"], 12);
    let r = s
        .call("read_file", json!({"path": path.to_string_lossy()}))
        .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(sc(&r)["content"], "hello, file!");
    assert_eq!(sc(&r)["encoding"], "utf-8");
    assert_eq!(sc(&r)["size"], 12);
}

#[tokio::test]
async fn read_binary_fallback() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let dir = unique_dir("binary");
    let path = dir.join("bin.dat");
    // Bytes \x00\x01\x02\xff\xfe as base64.
    let r = s
        .call(
            "write_file",
            json!({"path": path.to_string_lossy(), "content": "AAEC//4=", "base64_encoded": true}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true);
    let r = s
        .call("read_file", json!({"path": path.to_string_lossy()}))
        .await;
    assert_eq!(sc(&r)["encoding"], "base64");
    let decoded = base64_decode(sc(&r)["content"].as_str().unwrap());
    assert_eq!(decoded, vec![0u8, 1, 2, 255, 254]);
}

#[tokio::test]
async fn read_file_explicit_base64_encoding() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let dir = unique_dir("explicit-base64");
    let path = dir.join("bin.dat");
    // Binary bytes written via base64, read back with encoding="base64".
    let r = s
        .call(
            "write_file",
            json!({"path": path.to_string_lossy(), "content": "AAEC//5BAEI=", "base64_encoded": true}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true);
    let r = s
        .call(
            "read_file",
            json!({"path": path.to_string_lossy(), "encoding": "base64"}),
        )
        .await;
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(sc(&r)["encoding"], "base64");
    assert_eq!(sc(&r)["content"], "AAEC//5BAEI=");
    assert_eq!(
        base64_decode(sc(&r)["content"].as_str().unwrap()),
        vec![0u8, 1, 2, 255, 254, 65, 0, 66]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn base64_decode(s: &str) -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}

#[tokio::test]
async fn read_not_found_and_redaction() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    // A nonexistent path that embeds the token: the error must not leak it.
    let r = s
        .call(
            "read_file",
            json!({"path": format!("/tmp/{}/nope.txt", s.token)}),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    let err = sc(&r)["error"].as_str().unwrap();
    assert!(err.contains("Not found"), "error: {err}");
    assert!(!err.contains(&s.token), "token leaked in error: {err}");
    assert!(err.contains("<token>"), "token not redacted: {err}");
    // A nonexistent path under the home dir: the home path is replaced by ~.
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/void".to_string());
    let r = s
        .call(
            "read_file",
            json!({"path": format!("{home}/pcms-no-such-file-xyzzy")}),
        )
        .await;
    let err = sc(&r)["error"].as_str().unwrap();
    assert!(!err.contains(&home), "home path leaked in error: {err}");
    assert!(err.contains('~'), "home path not redacted to ~: {err}");
}

#[tokio::test]
async fn limits_oversize_read_write() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let dir = unique_dir("limits");
    let big = dir.join("big.bin");
    std::fs::write(&big, vec![b'x'; 2 * 1024 * 1024]).unwrap();
    let r = s
        .call("read_file", json!({"path": big.to_string_lossy()}))
        .await;
    let err = sc(&r)["error"].as_str().unwrap();
    assert!(
        err.to_lowercase().contains("too large"),
        "2 MiB read with a 1 MiB cap should fail: {err}"
    );
    let payload = "y".repeat(2 * 1024 * 1024);
    let r = s
        .call(
            "write_file",
            json!({"path": dir.join("big2.txt").to_string_lossy(), "content": payload}),
        )
        .await;
    let err = sc(&r)["error"].as_str().unwrap();
    assert!(
        err.to_lowercase().contains("too large"),
        "2 MiB write with a 1 MiB cap should fail: {err}"
    );
}

#[tokio::test]
async fn list_directory_basic_and_recursive() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let dir = unique_dir("listdir");
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    std::fs::write(dir.join("b.txt"), "b").unwrap();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("c.txt"), "c").unwrap();
    let r = s
        .call("list_directory", json!({"path": dir.to_string_lossy()}))
        .await;
    assert!(sc(&r)["count"].as_i64().unwrap() >= 2);
    let names: Vec<&str> = sc(&r)["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"a.txt") && names.contains(&"b.txt"));
    assert_eq!(sc(&r)["truncated"], false);
    // Recursive finds the nested file too.
    let r = s
        .call(
            "list_directory",
            json!({"path": dir.to_string_lossy(), "recursive": true}),
        )
        .await;
    let names: Vec<&str> = sc(&r)["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"c.txt"));
    // Not found → error.
    let r = s
        .call(
            "list_directory",
            json!({"path": "/definitely/not/here/xyzzy"}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().unwrap().contains("Not found"));
    // Not a directory → error.
    let r = s
        .call(
            "list_directory",
            json!({"path": dir.join("a.txt").to_string_lossy()}),
        )
        .await;
    assert!(sc(&r)["error"]
        .as_str()
        .unwrap()
        .contains("Not a directory"));
}

#[tokio::test]
async fn system_info_fields_and_os_version() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s.call("system_info", json!({})).await;
    let info = sc(&r);
    for key in [
        "hostname",
        "os",
        "os_version",
        "architecture",
        "cpu_count_logical",
        "cpu_count_physical",
        "cpu_percent",
        "ram_total_gb",
        "ram_used_gb",
        "ram_percent",
        "gpu",
        "server_version",
    ] {
        assert!(info.get(key).is_some(), "missing field {key}");
    }
    assert!(info["gpu"].is_array());
    assert_eq!(info["server_version"], pcms::VERSION);
    // Wave-1 bug: os_version was "" on this host; the uname fix must
    // produce a non-empty kernel version string.
    assert!(
        !info["os_version"].as_str().unwrap().is_empty(),
        "os_version must not be empty"
    );
    assert!(info["ram_total_gb"].as_f64().unwrap() > 0.0);
}

#[tokio::test]
async fn process_lifecycle_exit_codes_and_reap() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    // Running job: exit_code is None while running.
    let r = s
        .call("start_process", json!({"command": "sleep 20"}))
        .await;
    let pid = sc(&r)["pid"].as_i64().unwrap();
    let r = s.call("get_process_output", json!({"pid": pid})).await;
    assert_eq!(sc(&r)["running"], true);
    assert!(sc(&r)["exit_code"].is_null());
    let r = s.call("kill_process", json!({"pid": pid})).await;
    assert_eq!(sc(&r)["killed"], true);
    // Exit codes 0 and 3, then reap: the next poll is not-tracked.
    for (cmd, want) in [("exit 0", 0), ("exit 3", 3)] {
        let r = s.call("start_process", json!({"command": cmd})).await;
        let pid = sc(&r)["pid"].as_i64().unwrap();
        let mut code = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let r = s.call("get_process_output", json!({"pid": pid})).await;
            if !sc(&r)["running"].as_bool().unwrap() {
                code = sc(&r)["exit_code"].as_i64();
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(code, Some(want), "exit code for {cmd}");
        let r = s.call("get_process_output", json!({"pid": pid})).await;
        assert!(
            sc(&r)["error"].as_str().unwrap().contains("not tracked"),
            "reaped PID should be not-tracked: {}",
            sc(&r)
        );
    }
}

#[tokio::test]
async fn process_tree_kill() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    // shell → two sleep children (the trailing `wait` keeps the shell
    // alive instead of exec-ing the last sleep).
    let r = s
        .call(
            "start_process",
            json!({"command": "sleep 31 & sleep 31 & wait"}),
        )
        .await;
    let pid = sc(&r)["pid"].as_i64().unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        any_process_cmdline_contains("sleep 31"),
        "test setup: sleep 31 children should exist before the kill"
    );
    let r = s.call("kill_process", json!({"pid": pid})).await;
    assert_eq!(sc(&r)["killed"], true);
    assert!(
        sc(&r)["processes"].as_i64().unwrap() >= 3,
        "expected the whole 3-process tree: {}",
        sc(&r)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while any_process_cmdline_contains("sleep 31") && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        !any_process_cmdline_contains("sleep 31"),
        "a sleep 31 descendant survived kill_process"
    );
}

#[tokio::test]
async fn kill_and_poll_unknown_pid_errors() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s
        .call("get_process_output", json!({"pid": 999999999}))
        .await;
    assert!(sc(&r)["error"].as_str().is_some());
    let r = s.call("kill_process", json!({"pid": 999999999})).await;
    assert_eq!(sc(&r)["error"], "No process with PID 999999999");
}

/// Spawn a `sleep 30` this test owns. `own_group` puts it in its own
/// process group (like a tracked job); otherwise it shares the test
/// process's group — which the server under test also shares.
#[cfg(unix)]
fn spawn_sleep(own_group: bool) -> Child {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new("sleep");
    cmd.arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if own_group {
        cmd.process_group(0);
    }
    cmd.spawn().expect("spawn sleep")
}

#[cfg(unix)]
#[tokio::test]
async fn kill_untracked_and_protected_pids_denied() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    // Untracked live PID (own group, so only the untracked rule bites):
    // denied, and still alive afterwards.
    let mut untracked = spawn_sleep(true);
    let r = s.call("kill_process", json!({"pid": untracked.id()})).await;
    assert!(
        sc(&r)["error"]
            .as_str()
            .unwrap()
            .contains("not started via"),
        "untracked kill must be denied: {}",
        sc(&r)
    );
    assert!(
        untracked.try_wait().unwrap().is_none(),
        "untracked sleep died"
    );
    // Protected PIDs: 1, 0, negative, and the server itself.
    let server_pid = s.child.as_ref().unwrap().id();
    for pid in [1i64, 0, -1, server_pid as i64] {
        let r = s.call("kill_process", json!({"pid": pid})).await;
        assert!(
            sc(&r)["error"].as_str().unwrap().contains("Refusing"),
            "pid {pid} must be refused: {}",
            sc(&r)
        );
    }
    // A member of the server's process group is refused too.
    let mut sibling = spawn_sleep(false);
    let r = s.call("kill_process", json!({"pid": sibling.id()})).await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("process group"),
        "server-group member must be refused: {}",
        sc(&r)
    );
    assert!(sibling.try_wait().unwrap().is_none(), "sibling sleep died");
    // Cleanup: only the sleeps this test spawned.
    for child in [&mut untracked, &mut sibling] {
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn kill_allow_untracked_opt_in_still_protects_server_group() {
    let mut s = Server::spawn(&["[safety.kill]", "allow_untracked = true"]);
    s.wait_health().await;
    // Opt-in: an untracked PID outside the server's group can be killed.
    let mut untracked = spawn_sleep(true);
    let r = s.call("kill_process", json!({"pid": untracked.id()})).await;
    assert_eq!(sc(&r)["killed"], true, "allow_untracked kill: {}", sc(&r));
    assert!(untracked.wait().is_ok());
    // But PID 1 and server-group members stay refused.
    let r = s.call("kill_process", json!({"pid": 1})).await;
    assert!(sc(&r)["error"].as_str().unwrap().contains("Refusing"));
    let mut sibling = spawn_sleep(false);
    let r = s.call("kill_process", json!({"pid": sibling.id()})).await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("process group"),
        "server-group member must stay refused: {}",
        sc(&r)
    );
    assert!(sibling.try_wait().unwrap().is_none(), "sibling sleep died");
    sibling.kill().unwrap();
    sibling.wait().unwrap();
}

#[tokio::test]
async fn process_count_cap_enforced() {
    let mut s = Server::spawn(&["[safety.process]", "max_processes = 1"]);
    s.wait_health().await;
    let r = s
        .call("start_process", json!({"command": "sleep 20"}))
        .await;
    let pid = sc(&r)["pid"].as_i64().unwrap();
    let r = s
        .call("start_process", json!({"command": "sleep 20"}))
        .await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("Too many"),
        "second start over cap must fail: {}",
        sc(&r)
    );
    let r = s.call("kill_process", json!({"pid": pid})).await;
    assert_eq!(sc(&r)["killed"], true);
    // Slot freed: starting works again.
    let r = s
        .call("start_process", json!({"command": "sleep 20"}))
        .await;
    let pid = sc(&r)["pid"].as_i64().unwrap();
    let r = s.call("kill_process", json!({"pid": pid})).await;
    assert_eq!(sc(&r)["killed"], true);
}

#[tokio::test]
async fn process_disk_cap_watcher_kills_job() {
    let mut s = Server::spawn(&["[safety.process]", "output_disk_cap_bytes = 1024"]);
    s.wait_health().await;
    // Finite producer (~288 KB) then sleep: over the 1 KiB disk cap
    // while still running, so the watcher must kill + untrack it.
    let r = s
        .call("start_process", json!({"command": "seq 1 50000; sleep 30"}))
        .await;
    let pid = sc(&r)["pid"].as_i64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut gone = false;
    while Instant::now() < deadline {
        let r = s.call("get_process_output", json!({"pid": pid})).await;
        if sc(&r)["error"]
            .as_str()
            .map(|e| e.contains("not tracked"))
            .unwrap_or(false)
        {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(gone, "disk-cap watcher did not kill/untrack pid {pid}");
}

#[tokio::test]
async fn list_directory_entry_cap_truncates() {
    let mut s = Server::spawn(&["max_list_entries = 2"]);
    s.wait_health().await;
    let dir = unique_dir("listcap");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(dir.join(name), "x").unwrap();
    }
    let r = s
        .call("list_directory", json!({"path": dir.to_string_lossy()}))
        .await;
    assert_eq!(sc(&r)["count"], 2);
    assert_eq!(sc(&r)["truncated"], true);
}

#[tokio::test]
async fn ui_invalid_args_rejected_before_display() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    // Every one of these must fail validation (ValueError) without
    // touching a display: this host has none for the test server.
    let cases: Vec<(&str, Value)> = vec![
        ("click", json!({"x": 0, "y": 0, "clicks": 0})),
        ("click", json!({"x": 0, "y": 0, "clicks": 101})),
        ("move_mouse", json!({"x": 0, "y": 0, "duration": 31.0})),
        ("move_mouse", json!({"x": 0, "y": 0, "duration": -1.0})),
        ("scroll", json!({"amount": 10001})),
        ("scroll", json!({"amount": -10001})),
        ("type_text", json!({"text": "hi", "interval": 6.0})),
        (
            "type_text",
            json!({"text": "x".repeat(102_401), "interval": 0.0}),
        ),
        ("take_screenshot", json!({"delay": 11.0})),
        ("take_screenshot", json!({"delay": -1.0})),
    ];
    for (tool, args) in cases {
        let r = s.call(tool, args).await;
        let err = sc(&r)["error"].as_str().unwrap_or("");
        assert!(
            err.contains("ValueError"),
            "{tool} invalid args must be a validation error, got: {}",
            sc(&r)
        );
    }
}

#[tokio::test]
async fn download_small_missing_and_cap() {
    let files = FileServer::start();
    let base = format!("http://127.0.0.1:{}/", files.port);
    // Loopback target: opt in to private addresses explicitly.
    let mut s = Server::spawn(&["[safety.network]", "allow_private = true"]);
    s.wait_health().await;
    let dir = unique_dir("download");
    // Small download succeeds.
    let dest = dir.join("small.txt");
    let r = s
        .call(
            "download_file",
            json!({"url": format!("{base}small"), "destination": dest.to_string_lossy()}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true);
    assert_eq!(sc(&r)["size"], 11);
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "hello world");
    // Redirect is followed (and re-validated) when allowed.
    let dest_redir = dir.join("redirect.txt");
    let r = s
        .call(
            "download_file",
            json!({"url": format!("{base}redirect"), "destination": dest_redir.to_string_lossy()}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true, "redirect download: {r}");
    assert_eq!(std::fs::read_to_string(&dest_redir).unwrap(), "hello world");
    // 404 → error, and the destination is NOT created.
    let dest404 = dir.join("missing.txt");
    let r = s
        .call(
            "download_file",
            json!({"url": format!("{base}missing"), "destination": dest404.to_string_lossy()}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().is_some());
    assert!(!dest404.exists());
    // Cap: a second server with a 100-byte download cap.
    let mut capped = Server::spawn(&[
        "max_download_bytes = 100",
        "[safety.network]",
        "allow_private = true",
    ]);
    capped.wait_health().await;
    let dest_big = dir.join("big.bin");
    let r = capped
        .call(
            "download_file",
            json!({"url": format!("{base}big"), "destination": dest_big.to_string_lossy()}),
        )
        .await;
    assert_eq!(sc(&r)["error"], "Download exceeded 100 bytes; aborted");
    assert!(
        !dest_big.exists(),
        "the over-cap partial file must be deleted"
    );
}

#[tokio::test]
async fn download_ssrf_blocked_by_default() {
    let files = FileServer::start();
    let base = format!("http://127.0.0.1:{}/", files.port);
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let dir = unique_dir("download-ssrf");
    // Loopback is blocked by default, and neither the destination nor
    // its (nonexistent) parent directory is created.
    let dest = dir.join("sub").join("small.txt");
    let r = s
        .call(
            "download_file",
            json!({"url": format!("{base}small"), "destination": dest.to_string_lossy()}),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(sc(&r)["error"].as_str().is_some(), "loopback: {r}");
    assert!(!dest.exists());
    assert!(!dir.join("sub").exists(), "parent must not be created");
    // Non-http scheme and URL credentials are rejected.
    for url in [
        "file:///etc/passwd".to_string(),
        format!("http://user:pass@127.0.0.1:{}/small", files.port),
    ] {
        let dest = dir.join("nope.txt");
        let r = s
            .call(
                "download_file",
                json!({"url": url, "destination": dest.to_string_lossy()}),
            )
            .await;
        assert!(sc(&r)["error"].as_str().is_some(), "{url}: {r}");
        assert!(!dest.exists());
    }
    // allowed_hosts mismatch blocks even with allow_private on.
    let mut restricted = Server::spawn(&[
        "[safety.network]",
        "allow_private = true",
        "[safety.download]",
        "allowed_hosts = [\"example.com\"]",
    ]);
    restricted.wait_health().await;
    let dest = dir.join("restricted.txt");
    let r = restricted
        .call(
            "download_file",
            json!({"url": format!("{base}small"), "destination": dest.to_string_lossy()}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "allowed_hosts: {r}");
    assert!(!dest.exists());
}

#[tokio::test]
async fn shell_allowlist_default_gates_commands() {
    // Default config: allowlist mode. The default list is
    // platform-native (Unix tools vs Windows System32 .exe tools),
    // so the allowed-command probe differs per platform.
    let mut s = Server::spawn_raw(&[]);
    s.wait_health().await;
    // Allowed command works.
    #[cfg(not(windows))]
    {
        let r = s.call("shell_exec", json!({"command": "echo hello"})).await;
        assert_eq!(sc(&r)["stdout"], "hello\n", "echo: {r}");
        assert_eq!(sc(&r)["exit_code"], 0);
    }
    #[cfg(windows)]
    {
        let r = s.call("shell_exec", json!({"command": "hostname"})).await;
        assert_eq!(sc(&r)["exit_code"], 0, "hostname: {r}");
        assert!(!sc(&r)["stdout"].as_str().unwrap_or("").is_empty());
        // Full .exe path matches by basename; backslashes survive.
        let r = s
            .call(
                "shell_exec",
                json!({"command": r"C:\Windows\System32\hostname.exe"}),
            )
            .await;
        assert_eq!(sc(&r)["exit_code"], 0, "hostname.exe path: {r}");
        // cmd.exe built-ins are not executables and are not defaulted.
        let r = s.call("shell_exec", json!({"command": "echo hello"})).await;
        assert!(sc(&r)["error"].as_str().is_some(), "echo builtin: {r}");
    }
    // Pipe / metacharacters rejected.
    for cmd in ["echo hi | cat", "echo hi; echo bye", "echo $(id)"] {
        let r = s.call("shell_exec", json!({"command": cmd})).await;
        assert!(sc(&r)["error"].as_str().is_some(), "{cmd}: {r}");
    }
    // Non-listed command rejected.
    let r = s
        .call("shell_exec", json!({"command": "curl http://127.0.0.1/"}))
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "curl: {r}");
    // start_process is gated the same way.
    let r = s
        .call("start_process", json!({"command": "echo hi | cat"}))
        .await;
    assert!(
        sc(&r)["error"].as_str().is_some(),
        "start_process pipe: {r}"
    );
    #[cfg(not(windows))]
    let start_cmd = "sleep 1";
    #[cfg(windows)]
    let start_cmd = "ping -n 2 127.0.0.1";
    let r = s.call("start_process", json!({"command": start_cmd})).await;
    assert!(sc(&r)["pid"].as_u64().is_some(), "start_process: {r}");
}

#[tokio::test]
async fn shell_deny_mode_and_unrestricted_regression() {
    let mut denied = Server::spawn_raw(&["[safety.shell]", "mode = \"deny\""]);
    denied.wait_health().await;
    let r = denied
        .call("shell_exec", json!({"command": "echo hello"}))
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "deny: {r}");
    let r = denied
        .call("start_process", json!({"command": "echo hello"}))
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "deny start: {r}");
    // Unrestricted (harness default) keeps full shell syntax.
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s
        .call("shell_exec", json!({"command": "echo hi | tr a-z A-Z"}))
        .await;
    assert_eq!(sc(&r)["stdout"], "HI\n", "unrestricted pipe: {r}");
}

#[tokio::test]
async fn self_protection_blocks_config_state_and_binary_writes() {
    let mut s = Server::spawn_raw(&[]);
    s.wait_health().await;
    // write_file into config/state dirs is refused; conf.toml intact.
    let conf = s.config_dir.join("conf.toml");
    let before = std::fs::read_to_string(&conf).unwrap();
    for target in [
        conf.clone(),
        s.state_dir.join("procs.json"),
        s.state_dir.join("..").join("pcms").join("evil.txt"),
    ] {
        let r = s
            .call(
                "write_file",
                json!({"path": target.to_string_lossy(), "content": "pwned"}),
            )
            .await;
        assert!(
            sc(&r)["error"].as_str().is_some(),
            "write {}: {r}",
            target.display()
        );
    }
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), before);
    // The running binary itself (this test's server binary path).
    let r = s
        .call("write_file", json!({"path": bin(), "content": "pwned"}))
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "binary write: {r}");
    // Sibling-prefix path is allowed.
    let dir = unique_dir("self-protect-ok");
    let ok = dir.join("state-evil.txt");
    let r = s
        .call(
            "write_file",
            json!({"path": ok.to_string_lossy(), "content": "fine"}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true, "sibling write: {r}");
}

#[tokio::test]
async fn concurrency_health_stays_fast() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let stop = Arc::new(AtomicBool::new(false));
    let max_health_ms = Arc::new(AtomicU64::new(0));
    let client = s.client();
    let url = s.url("/health");
    let stop2 = stop.clone();
    let max2 = max_health_ms.clone();
    let poller = tokio::spawn(async move {
        while !stop2.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            let _ = client.get(&url).send().await;
            let ms = t0.elapsed().as_millis() as u64;
            max2.fetch_max(ms, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    // 4 concurrent system_info calls (each samples CPU for 1 s) must
    // finish in < 4 s wall time — i.e. they really run concurrently.
    // (tokio::join! polls all four on this task; no 'static spawn needed.)
    let started = Instant::now();
    let (r1, r2, r3, r4) = tokio::join!(
        s.call("system_info", json!({})),
        s.call("system_info", json!({})),
        s.call("system_info", json!({})),
        s.call("system_info", json!({})),
    );
    for r in [&r1, &r2, &r3, &r4] {
        assert!(sc(r)["hostname"].is_string());
    }
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "4 concurrent system_info took {:?}",
        started.elapsed()
    );
    stop.store(true, Ordering::Relaxed);
    let _ = poller.await;
    assert!(
        max_health_ms.load(Ordering::Relaxed) < 1000,
        "a /health poll took >= 1 s while system_info ran"
    );
}

#[tokio::test]
async fn restart_resilience_registry_survives() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s
        .call("start_process", json!({"command": "sleep 20"}))
        .await;
    let pid = sc(&r)["pid"].as_i64().unwrap();
    s.restart().await;
    // The registry is on disk: the job is still tracked and its output
    // still readable after the restart…
    let r = s.call("get_process_output", json!({"pid": pid})).await;
    assert_eq!(sc(&r)["running"], true);
    // …but the exit code is unknowable without the in-memory handle.
    assert!(sc(&r)["exit_code"].is_null());
    // …and a second client session just works.
    let r = s.call("system_info", json!({})).await;
    assert!(sc(&r)["hostname"].is_string());
    let r = s.call("kill_process", json!({"pid": pid})).await;
    assert_eq!(sc(&r)["killed"], true);
}

#[tokio::test]
async fn screenshot_returns_no_tool_error_on_this_host() {
    // Host-capability gate: only assert the exact error when no capture
    // tool exists on PATH (verified: no scrot/gnome-screenshot/import).
    let has_tool = ["scrot", "gnome-screenshot", "import"].iter().any(|t| {
        Command::new("which")
            .arg(t)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    });
    if has_tool {
        println!("a screenshot tool exists on PATH; skipping no-tool assertion");
        return;
    }
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s.call("take_screenshot", json!({})).await;
    assert_eq!(
        sc(&r)["error"],
        "No screenshot tool found. On Linux install scrot: sudo apt install scrot"
    );
}

#[tokio::test]
async fn input_validation_without_display() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    // Unknown key: exact Python message, no display needed.
    let r = s.call("press_key", json!({"key": "ctrl+nosuchkey"})).await;
    assert_eq!(
        sc(&r)["error"],
        "ValueError: unknown key 'nosuchkey' in 'ctrl+nosuchkey'"
    );
    let r = s.call("press_key", json!({"key": "ctrl+"})).await;
    assert_eq!(sc(&r)["error"], "ValueError: cannot parse key 'ctrl+'");
    // Empty text types nothing and succeeds without a display.
    let r = s.call("type_text", json!({"text": ""})).await;
    assert_eq!(sc(&r)["success"], true);
    assert_eq!(sc(&r)["length"], 0);
    // Out-of-range click fails in coordinate mapping, before any display.
    let r = s.call("click", json!({"x": 100000, "y": 0})).await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("outside the"),
        "click error: {}",
        sc(&r)
    );
}

/// Env for `pcms` CLI invocations in the CLI tests: temp XDG homes
/// plus deliberately bogus legacy variables, which the binary must
/// ignore (if it ever read them, the test would start on the wrong port
/// with the wrong token and fail).
fn cli_env(config_home: &Path, state_home: &Path) -> Vec<(String, String)> {
    vec![
        (
            "XDG_CONFIG_HOME".into(),
            config_home.to_string_lossy().into_owned(),
        ),
        (
            "XDG_STATE_HOME".into(),
            state_home.to_string_lossy().into_owned(),
        ),
        ("REMOTE_PC_MCP_TOKEN".into(), "bogus-legacy-token".into()),
        ("REMOTE_PC_MCP_PORT".into(), "1".into()),
        (
            "REMOTE_PC_MCP_HOME".into(),
            "/nonexistent-legacy-home".into(),
        ),
    ]
}

fn run_cli_with_env(args: &[&str], env: &[(String, String)]) -> (bool, String, String) {
    let mut cmd = Command::new(bin());
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The token `pcms init` wrote, read back from the config file
/// (test-only: the token itself is never printed by `init`).
fn token_from_conf(conf_path: &Path) -> String {
    let text = std::fs::read_to_string(conf_path).unwrap();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("token = \"") {
            return v.strip_suffix('"').unwrap().to_string();
        }
    }
    panic!("no token line in {conf_path:?}");
}

#[tokio::test]
async fn init_creates_config_and_refuses_overwrite() {
    let config_home = unique_dir("init-xdg-config");
    let state_home = unique_dir("init-xdg-state");
    let env = cli_env(&config_home, &state_home);
    let conf_path = config_home.join("pcms").join("conf.toml");

    let (ok, stdout, stderr) = run_cli_with_env(&["init"], &env);
    assert!(ok, "pcms init failed: {stdout} {stderr}");
    assert!(
        stdout.contains(&conf_path.display().to_string()),
        "init should print the path it wrote: {stdout}"
    );
    assert!(conf_path.exists(), "conf.toml was not created");
    let token = token_from_conf(&conf_path);
    assert_eq!(token.len(), 64, "init token must be 32 bytes hex");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(!stdout.contains(&token), "init must never print the token");
    assert!(!stderr.contains(&token), "init must never log the token");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&conf_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "conf.toml must be 0600");
        let mode = std::fs::metadata(config_home.join("pcms"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "config dir must be 0700");
    }

    let (ok, _, stderr) = run_cli_with_env(&["init"], &env);
    assert!(!ok, "second init must refuse to overwrite");
    assert!(
        stderr.contains("already exists"),
        "second init should say the file exists: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

#[tokio::test]
async fn skills_command_prints_json_and_writes_skill_without_token() {
    let config_home = unique_dir("skills-xdg-config");
    let state_home = unique_dir("skills-xdg-state");
    let env = cli_env(&config_home, &state_home);

    // Before init, the command still prints a valid default skill.
    let (ok, stdout, stderr) = run_cli_with_env(&["skills"], &env);
    assert!(ok, "pcms skills failed before init: {stdout} {stderr}");
    assert!(
        stdout.starts_with("---\nname: pcms\ndescription: "),
        "{stdout}"
    );
    assert!(
        stdout.contains("Configuration: not created yet"),
        "{stdout}"
    );

    let (ok, stdout, stderr) = run_cli_with_env(&["init"], &env);
    assert!(ok, "pcms init failed: {stdout} {stderr}");
    let conf_path = config_home.join("pcms").join("conf.toml");
    let token = token_from_conf(&conf_path);

    let (ok, stdout, stderr) = run_cli_with_env(&["skills"], &env);
    assert!(ok, "pcms skills failed: {stdout} {stderr}");
    assert!(stdout.contains("Configuration: loaded"), "{stdout}");
    assert!(stdout.contains("## CLI"), "{stdout}");
    assert!(!stdout.contains(&token), "skills leaked the token");

    let (ok, stdout, stderr) = run_cli_with_env(&["skills", "--json"], &env);
    assert!(ok, "pcms skills --json failed: {stdout} {stderr}");
    let bundle: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(bundle["format"], "agent-skills");
    assert_eq!(bundle["skills"][0]["path"], "pcms/SKILL.md");
    assert!(!stdout.contains(&token), "skills JSON leaked the token");

    let output_dir = unique_dir("skills-output");
    let output_arg = output_dir.to_string_lossy().into_owned();
    let (ok, stdout, stderr) = run_cli_with_env(&["skills", "--output", &output_arg], &env);
    assert!(ok, "pcms skills --output failed: {stdout} {stderr}");
    let skill_path = output_dir.join("pcms").join("SKILL.md");
    assert!(
        stdout.contains(&skill_path.display().to_string()),
        "{stdout}"
    );
    let written = std::fs::read_to_string(&skill_path).unwrap();
    assert!(written.starts_with("---\nname: pcms\n"), "{written}");
    assert!(!written.contains(&token), "written skill leaked the token");

    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
    let _ = std::fs::remove_dir_all(&output_dir);
}

#[tokio::test]
async fn missing_config_fails_naming_path_and_init() {
    let config_home = unique_dir("missing-xdg-config");
    let state_home = unique_dir("missing-xdg-state");
    let env = cli_env(&config_home, &state_home);
    let conf_path = config_home.join("pcms").join("conf.toml");

    let (ok, _, stderr) = run_cli_with_env(&["status"], &env);
    assert!(!ok, "status with no config file must fail");
    assert!(
        stderr.contains(&conf_path.display().to_string()),
        "error must name the exact config path: {stderr}"
    );
    assert!(
        stderr.contains("pcms init"),
        "error must point at pcms init: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

#[tokio::test]
async fn cli_start_status_stop_cycle() {
    // Exercises the real `pcms init` + `start`/`status`/`stop` commands
    // (not `serve` directly) on fresh temp XDG homes + a free port. The
    // state-dir cwd check in is_our_pid keeps this hermetic when other
    // tests' servers run in parallel: only servers whose cwd is THIS
    // state dir count as ours.
    let config_home = unique_dir("cli-xdg-config");
    let state_home = unique_dir("cli-xdg-state");
    let env = cli_env(&config_home, &state_home);
    let conf_path = config_home.join("pcms").join("conf.toml");
    let port = free_port();

    let (ok, stdout, stderr) = run_cli_with_env(&["init"], &env);
    assert!(ok, "pcms init failed: {stdout} {stderr}");
    // Point the generated config at the free port with lowered caps.
    // (Appending is safe: only `token` is a live key in the template;
    // everything else is commented out.)
    let mut conf = std::fs::read_to_string(&conf_path).unwrap();
    conf.push_str(&format!(
        "host = \"127.0.0.1\"\nport = {port}\nmax_read_bytes = {}\nmax_write_bytes = {}\nmax_shell_timeout = 10\n",
        1024 * 1024,
        1024 * 1024,
    ));
    std::fs::write(&conf_path, conf).unwrap();
    let token = token_from_conf(&conf_path);

    // Make sure nothing stale is left behind even if the test fails midway.
    let _ = run_cli_with_env(&["stop"], &env);
    let (ok, stdout, stderr) = run_cli_with_env(&["start"], &env);
    assert!(ok, "pcms start failed: {stdout} {stderr}");
    assert!(stdout.contains("is running"), "start output: {stdout}");
    // The server that came up must answer with the config-file token
    // (not the bogus legacy one): the live proof that legacy env vars
    // are ignored.
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let resp = client
        .get(format!("http://127.0.0.1:{port}/health"))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "health on conf port {port}");
    let resp = client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let (ok, stdout, _) = run_cli_with_env(&["status"], &env);
    assert!(ok, "pcms status should exit 0 while running: {stdout}");
    assert!(stdout.contains("is running"), "status output: {stdout}");
    let (ok, stdout, _) = run_cli_with_env(&["start"], &env);
    assert!(ok, "second start should report already running: {stdout}");
    assert!(
        stdout.contains("already running"),
        "second start output: {stdout}"
    );
    let (ok, stdout, _) = run_cli_with_env(&["stop"], &env);
    assert!(ok, "pcms stop failed: {stdout}");
    assert!(stdout.contains("stopped"), "stop output: {stdout}");
    let (ok, stdout, _) = run_cli_with_env(&["status"], &env);
    assert!(!ok, "status after stop should fail: {stdout}");
    assert!(stdout.contains("is stopped"), "status output: {stdout}");
    // `status` after stop exits 3 — check the code explicitly.
    let mut cmd = Command::new(bin());
    cmd.args(["status"]);
    for (k, v) in &env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "status after stop should exit 3: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

#[test]
fn cli_tunnel_status_and_disable_are_offline() {
    // `tunnel status`/`disable` never touch the network: status reads
    // config + persisted identity only, disable rewrites conf.toml.
    // (`tunnel enable` provisions against the relay, so it is covered
    // by unit tests + manual E2E, not this suite.)
    let config_home = unique_dir("cli-tunnel-config");
    let state_home = unique_dir("cli-tunnel-state");
    let env = cli_env(&config_home, &state_home);
    let conf_path = config_home.join("pcms").join("conf.toml");

    let (ok, stdout, stderr) = run_cli_with_env(&["init"], &env);
    assert!(ok, "pcms init failed: {stdout} {stderr}");
    let mut conf = std::fs::read_to_string(&conf_path).unwrap();
    assert!(conf.contains("[tunnel]"), "init template: {conf}");
    assert!(conf.contains("# enabled = false"), "init template: {conf}");
    // Pin to a free port: the template default (8765) may have a real
    // server answering /health, which would flip the status line.
    conf.push_str(&format!("host = \"127.0.0.1\"\nport = {}\n", free_port()));
    std::fs::write(&conf_path, conf).unwrap();

    let (ok, stdout, stderr) = run_cli_with_env(&["tunnel", "status"], &env);
    assert!(ok, "tunnel status failed: {stdout} {stderr}");
    assert!(stdout.contains("tunnel: disabled"), "{stdout}");
    assert!(stdout.contains("not provisioned yet"), "{stdout}");
    assert!(stdout.contains("https://opentunnel.xyz"), "{stdout}");
    assert!(stdout.contains("hosted default"), "{stdout}");
    assert!(stdout.contains("not running"), "{stdout}");

    let (ok, stdout, stderr) = run_cli_with_env(&["tunnel", "disable"], &env);
    assert!(ok, "tunnel disable failed: {stdout} {stderr}");
    assert!(stdout.contains("Public tunnel disabled"), "{stdout}");
    let conf = std::fs::read_to_string(&conf_path).unwrap();
    assert!(conf.contains("[tunnel]\nenabled = false"), "{conf}");

    // Help lists the tunnel subcommand; its own help lists the verbs.
    let (ok, stdout, _) = run_cli_with_env(&["--help"], &env);
    assert!(ok);
    assert!(stdout.contains("tunnel"), "help: {stdout}");
    let (ok, stdout, _) = run_cli_with_env(&["tunnel", "--help"], &env);
    assert!(ok);
    for verb in ["enable", "disable", "status"] {
        assert!(stdout.contains(verb), "tunnel help: {stdout}");
    }

    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

#[tokio::test]
async fn cli_stop_restart_refuse_unidentified_responding_server() {
    // A server started under one XDG home, addressed from another:
    // /health responds, but no pid file / verified PID exists for the
    // second home. stop/restart must refuse (exit 1) without killing
    // by port or starting a second instance; status reports it with
    // config/state context. The original server keeps running.
    let mut s = Server::spawn_raw(&[]);
    s.wait_health().await;
    let config_home = unique_dir("foreign-xdg-config");
    let state_home = unique_dir("foreign-xdg-state");
    let config_dir = config_home.join("pcms");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(state_home.join("pcms")).unwrap();
    let conf_path = config_dir.join("conf.toml");
    std::fs::write(
        &conf_path,
        format!(
            "token = \"{}\"\nhost = \"127.0.0.1\"\nport = {}\n",
            s.token, s.port
        ),
    )
    .unwrap();
    let env = cli_env(&config_home, &state_home);

    let (ok, stdout, stderr) = run_cli_with_env(&["status"], &env);
    assert!(
        ok,
        "status should exit 0 for a responding server: {stdout} {stderr}"
    );
    assert!(stdout.contains("not started by this CLI"), "{stdout}");
    assert!(
        stdout.contains(&conf_path.display().to_string()),
        "{stdout}"
    );
    assert!(
        stdout.contains(&state_home.join("pcms").display().to_string()),
        "{stdout}"
    );

    for cmd in ["stop", "restart"] {
        let mut c = Command::new(bin());
        c.arg(cmd);
        for (k, v) in &env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{cmd} must exit 1: {stdout} {stderr}"
        );
        assert!(stderr.contains("cannot identify it"), "{cmd}: {stderr}");
        assert!(stderr.contains("will not kill"), "{cmd}: {stderr}");
        assert!(stderr.contains("XDG_CONFIG_HOME"), "{cmd}: {stderr}");
        assert!(!stdout.contains("already stopped"), "{cmd}: {stdout}");
        if cmd == "restart" {
            assert!(stderr.contains("No second instance"), "{stderr}");
        }
    }
    // Untouched: still answering health.
    let resp = s.client().get(s.url("/health")).send().await.unwrap();
    assert!(
        resp.status().is_success(),
        "foreign server must keep running"
    );
    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

/// The `New token: ...` line printed by `pcms rotate-token`.
fn new_token_from_stdout(stdout: &str) -> String {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix("New token: "))
        .expect("rotate-token must print the new token")
        .trim()
        .to_string()
}

#[tokio::test]
async fn rotate_token_full_cycle() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let server_pid = s.child.as_ref().map(|c| c.id());
    let old_token = s.token.clone();
    // A background job started BEFORE the rotation must stay tracked.
    let r = s
        .call("start_process", json!({"command": "sleep 30"}))
        .await;
    let job_pid = sc(&r)["pid"].as_i64().unwrap();
    let env = cli_env(&s.config_home, &s.state_home);
    let conf_path = s.config_home.join("pcms").join("conf.toml");

    let (ok, stdout, stderr) = run_cli_with_env(&["rotate-token"], &env);
    assert!(ok, "pcms rotate-token failed: {stdout} {stderr}");
    let new_token = new_token_from_stdout(&stdout);
    assert_eq!(
        stdout.matches(&new_token).count(),
        1,
        "new token must be printed exactly once: {stdout}"
    );
    assert_eq!(new_token.len(), 64, "new token must be 32 bytes hex");
    assert!(new_token.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(new_token, old_token);
    assert!(
        !stdout.contains(&old_token),
        "old token must not be printed: {stdout}"
    );
    assert!(
        !stderr.contains(&new_token),
        "new token must not be logged: {stderr}"
    );
    assert!(
        stdout.contains("Verified"),
        "rotate-token should report verification: {stdout}"
    );
    // The file holds the new token, still 0600.
    assert_eq!(token_from_conf(&conf_path), new_token);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&conf_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "conf.toml must stay 0600 after rotation");
    }
    // The server process was NOT restarted: same PID, still alive.
    assert_eq!(s.child.as_ref().map(|c| c.id()), server_pid);
    assert!(
        s.child.as_mut().unwrap().try_wait().unwrap().is_none(),
        "server must still be running after rotation"
    );
    // Old token is dead, new token works.
    let (status, _) = s
        .mcp_raw(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            Some(&old_token),
        )
        .await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNAUTHORIZED,
        "old token must be 401 after rotation"
    );
    let (status, body) = s
        .mcp_raw(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            Some(&new_token),
        )
        .await;
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "new token must work: {body}"
    );
    assert!(
        body["result"]["tools"].is_array(),
        "tools/list must return tools: {body}"
    );
    // The pre-rotation background job is still tracked, with the new token.
    s.token = new_token;
    let r = s.call("get_process_output", json!({"pid": job_pid})).await;
    assert_eq!(
        sc(&r)["running"],
        true,
        "job started before rotation must still be tracked: {}",
        sc(&r)
    );
    let r = s.call("kill_process", json!({"pid": job_pid})).await;
    assert_eq!(sc(&r)["killed"], true);
}

#[tokio::test]
async fn rotate_token_without_server_updates_file() {
    let config_home = unique_dir("rotate-no-server-xdg-config");
    let state_home = unique_dir("rotate-no-server-xdg-state");
    let env = cli_env(&config_home, &state_home);
    let conf_path = config_home.join("pcms").join("conf.toml");
    let (ok, _, stderr) = run_cli_with_env(&["init"], &env);
    assert!(ok, "pcms init failed: {stderr}");
    // Point the generated config at a free loopback port: the template
    // defaults to 8765, where a production server may answer /health,
    // and this test needs nothing listening at all.
    let port = free_port();
    let mut conf = std::fs::read_to_string(&conf_path).unwrap();
    conf.push_str(&format!("host = \"127.0.0.1\"\nport = {port}\n"));
    std::fs::write(&conf_path, conf).unwrap();
    let old_token = token_from_conf(&conf_path);
    let (ok, stdout, stderr) = run_cli_with_env(&["rotate-token"], &env);
    assert!(
        ok,
        "pcms rotate-token without a server must succeed: {stdout} {stderr}"
    );
    let new_token = new_token_from_stdout(&stdout);
    assert_ne!(new_token, old_token);
    assert_eq!(token_from_conf(&conf_path), new_token);
    assert!(
        stdout.contains("No server is running"),
        "rotate-token should say no server is running: {stdout}"
    );
    assert!(
        !stderr.contains(&new_token),
        "new token must not be logged: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

#[tokio::test]
async fn rotate_token_missing_config_fails_naming_path_and_init() {
    let config_home = unique_dir("rotate-missing-xdg-config");
    let state_home = unique_dir("rotate-missing-xdg-state");
    let env = cli_env(&config_home, &state_home);
    let conf_path = config_home.join("pcms").join("conf.toml");
    let (ok, stdout, stderr) = run_cli_with_env(&["rotate-token"], &env);
    assert!(!ok, "rotate-token with no config file must fail: {stdout}");
    assert!(
        stderr.contains(&conf_path.display().to_string()),
        "error must name the exact config path: {stderr}"
    );
    assert!(
        stderr.contains("pcms init"),
        "error must point at pcms init: {stderr}"
    );
    assert!(
        !stdout.contains("New token:"),
        "must not print a token on failure: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

#[tokio::test]
async fn config_watch_reloads_token_without_sighup() {
    // Proves the portable reload path: rewrite conf.toml in place (as
    // rotate-token does) WITHOUT signalling the server, and the server
    // must still pick the new token up. This is the only reload
    // trigger on platforms without SIGHUP.
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let server_pid = s.child.as_ref().map(|c| c.id());
    let old_token = s.token.clone();
    let new_token = random_token();
    let conf_path = s.config_home.join("pcms").join("conf.toml");
    let conf = std::fs::read_to_string(&conf_path).unwrap();
    let new_conf = conf.replacen(&old_token, &new_token, 1);
    assert_ne!(new_conf, conf, "test setup: token line must be replaced");
    std::fs::write(&conf_path, new_conf).unwrap();
    // Poll for the swap: the config watch runs every ~2 s.
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut swapped = false;
    while Instant::now() < deadline {
        let (status, _) = s.mcp_raw(list.clone(), Some(&new_token)).await;
        if status == reqwest::StatusCode::OK {
            swapped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        swapped,
        "server must pick the new token up via the config watch"
    );
    let (status, _) = s.mcp_raw(list, Some(&old_token)).await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNAUTHORIZED,
        "old token must be 401 after the watch reload"
    );
    assert_eq!(
        s.child.as_ref().map(|c| c.id()),
        server_pid,
        "server must not have restarted"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn read_file_special_files() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    // /proc files report stat size 0 but have real content: the size
    // reported must be the bytes actually read.
    let r = s.call("read_file", json!({"path": "/proc/version"})).await;
    let content = sc(&r)["content"].as_str().unwrap();
    assert!(!content.is_empty(), "/proc/version content: {r}");
    assert_eq!(
        sc(&r)["size"].as_u64().unwrap(),
        content.len() as u64,
        "reported size must be actual bytes read"
    );
    // A character device is rejected without opening it (promptly:
    // opening and reading /dev/zero would never finish).
    let started = Instant::now();
    let r = s.call("read_file", json!({"path": "/dev/zero"})).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    let err = sc(&r)["error"].as_str().unwrap();
    assert!(err.contains("Not a regular file"), "error: {err}");
    // A directory keeps its IsADirectory error.
    let dir = unique_dir("read-dir");
    let r = s
        .call("read_file", json!({"path": dir.to_string_lossy()}))
        .await;
    let err = sc(&r)["error"].as_str().unwrap();
    assert!(err.contains("IsADirectoryError"), "error: {err}");
    // A FIFO is rejected without opening it (opening would block
    // waiting for a writer).
    let fifo = dir.join("pipe");
    let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
    let started = Instant::now();
    let r = s
        .call("read_file", json!({"path": fifo.to_string_lossy()}))
        .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    let err = sc(&r)["error"].as_str().unwrap();
    assert!(err.contains("Not a regular file"), "error: {err}");
}

#[tokio::test]
async fn shell_exec_output_capped_per_stream() {
    let mut s = Server::spawn(&["max_shell_output_bytes = 65536"]);
    s.wait_health().await;
    let marker = "[output truncated: showing first 65536 bytes]";
    // Finite producer crossing the cap on stdout: exit 0 (draining
    // past the cap means the producer never blocks on a full pipe),
    // bounded length, marker present.
    let r = s
        .call(
            "shell_exec",
            json!({"command": "head -c 200000 /dev/zero | tr '\\0' x"}),
        )
        .await;
    assert_eq!(sc(&r)["exit_code"], 0, "result: {}", sc(&r));
    let stdout = sc(&r)["stdout"].as_str().unwrap();
    assert!(
        stdout.contains(marker),
        "stdout tail: {}",
        &stdout[stdout.len().saturating_sub(80)..]
    );
    assert!(
        stdout.len() <= 65536 + marker.len() + 1,
        "stdout len {} over cap",
        stdout.len()
    );
    assert!(stdout.starts_with("xxxx"));
    // Same on stderr.
    let r = s
        .call(
            "shell_exec",
            json!({"command": "head -c 200000 /dev/zero | tr '\\0' y >&2"}),
        )
        .await;
    assert_eq!(sc(&r)["exit_code"], 0, "result: {}", sc(&r));
    let stderr = sc(&r)["stderr"].as_str().unwrap();
    assert!(
        stderr.contains(marker),
        "stderr tail: {}",
        &stderr[stderr.len().saturating_sub(80)..]
    );
    assert!(
        stderr.len() <= 65536 + marker.len() + 1,
        "stderr len {} over cap",
        stderr.len()
    );
    assert!(stderr.starts_with("yyyy"));
}

#[tokio::test]
async fn shell_exec_timeout_with_large_output_returns_promptly() {
    let mut s = Server::spawn(&["max_shell_output_bytes = 65536"]);
    s.wait_health().await;
    let started = Instant::now();
    let r = s
        .call(
            "shell_exec",
            json!({"command": "head -c 5000000 /dev/zero | tr '\\0' x; sleep 60", "timeout": 1}),
        )
        .await;
    assert_eq!(sc(&r)["timed_out"], true);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "timeout path took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn process_output_bounded_by_cap() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let r = s
        .call("start_process", json!({"command": "seq 1 200000"}))
        .await;
    let pid = sc(&r)["pid"].as_i64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let stdout = loop {
        let r = s
            .call(
                "get_process_output",
                json!({"pid": pid, "tail_lines": 1000000}),
            )
            .await;
        if !sc(&r)["running"].as_bool().unwrap() {
            break sc(&r)["stdout"].as_str().unwrap().to_string();
        }
        assert!(Instant::now() < deadline, "seq job did not exit");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(
        stdout.starts_with("[output truncated]\n"),
        "stdout head: {}",
        &stdout[..stdout.len().min(80)]
    );
    assert!(
        stdout.len() <= 1024 * 1024 + "[output truncated]\n".len(),
        "stdout len {} over cap",
        stdout.len()
    );
    assert!(
        stdout.trim_end().ends_with("200000"),
        "stdout tail: {}",
        &stdout[stdout.len().saturating_sub(80)..]
    );
}

#[tokio::test]
async fn oversize_body_is_413_and_no_auth_is_401() {
    // Test config max_write_bytes = 1 MiB, so the derived body limit
    // is the 64 MiB floor.
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let big = vec![b'x'; 64 * 1024 * 1024 + 1];
    let resp = s
        .client()
        .post(s.url("/mcp"))
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", s.token))
        .body(big.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    // Auth is the outer layer: no token, oversize body -> 401, not
    // 413. Raw socket, headers only: the middleware answers before
    // the body is sent (a full upload would race the early response
    // and can broken-pipe on the client side).
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", s.port))
        .await
        .unwrap();
    let headers = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        big.len()
    );
    stream.write_all(headers.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => {
                response.extend_from_slice(&buf[..n]);
                if response.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Ok(Err(e)) => panic!("reading 401 response: {e}"),
        }
    }
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 401"),
        "no-auth oversize must be 401, got: {response}"
    );
}

#[tokio::test]
async fn failed_auth_rate_limited_after_limit() {
    let mut s = Server::spawn(&["auth_failure_limit = 3"]);
    s.wait_health().await;
    let init = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}},
    });
    for attempt in 1..=3 {
        let (status, _) = s.mcp_raw(init.clone(), Some("wrong-token")).await;
        assert_eq!(status, 401, "attempt {attempt}");
    }
    // Fourth attempt: 429 with Retry-After, even with the right token
    // (the pre-check refuses without authorising).
    let resp = s
        .client()
        .post(s.url("/mcp"))
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", s.token))
        .json(&init)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().contains_key("retry-after"));
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "Too many failed authentication attempts");
    // /health bypasses the limiter.
    let resp = s.client().get(s.url("/health")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
}

#[tokio::test]
async fn concurrency_bound_503_and_health_exempt() {
    let mut s = Server::spawn(&["max_concurrent_requests = 1"]);
    s.wait_health().await;
    // Occupy the single permit with a 3 s shell_exec in the background.
    let url = s.url("/mcp");
    let token = s.token.clone();
    let client = s.client();
    let background = tokio::spawn(async move {
        client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "shell_exec", "arguments": {"command": "sleep 3"}},
            }))
            .send()
            .await
            .unwrap()
            .status()
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    let (status, body) = s
        .mcp_raw(
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            Some(&s.token.clone()),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "Server busy");
    // /health bypasses the semaphore.
    let resp = s.client().get(s.url("/health")).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(background.await.unwrap(), 200);
}

#[tokio::test]
async fn short_token_serve_and_start_refuse() {
    let config_home = unique_dir("short-token-config");
    let state_home = unique_dir("short-token-state");
    let config_dir = config_home.join("pcms");
    std::fs::create_dir_all(&config_dir).unwrap();
    let conf_path = config_dir.join("conf.toml");
    std::fs::write(
        &conf_path,
        format!(
            "token = \"abc123\"\nhost = \"127.0.0.1\"\nport = {}\n",
            free_port()
        ),
    )
    .unwrap();
    let env = cli_env(&config_home, &state_home);
    for cmd in ["serve", "start"] {
        let (ok, stdout, stderr) = run_cli_with_env(&[cmd], &env);
        assert!(!ok, "pcms {cmd} with a short token must fail");
        assert!(
            stderr.contains(&conf_path.display().to_string()),
            "{cmd} error must name the config path: {stderr}"
        );
        assert!(
            stderr.contains("openssl rand -hex 32"),
            "{cmd} error must hint at generation: {stderr}"
        );
        assert!(
            !stderr.contains("abc123") && !stdout.contains("abc123"),
            "{cmd} must never echo the token: {stdout} {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

#[tokio::test]
async fn rotate_to_short_token_in_file_keeps_old_token() {
    let mut s = Server::spawn(&[]);
    s.wait_health().await;
    let conf_path = s.config_home.join("pcms").join("conf.toml");
    let conf = std::fs::read_to_string(&conf_path).unwrap();
    let new_conf = conf.replacen(&s.token.clone(), "abc123", 1);
    assert_ne!(new_conf, conf, "test setup: token line must be replaced");
    std::fs::write(&conf_path, new_conf).unwrap();
    // The config watch polls every ~2 s; give it time to see (and
    // refuse) the short token.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    let (status, _) = s.mcp_raw(list.clone(), Some(&s.token.clone())).await;
    assert_eq!(status, 200, "old token must keep working");
    let (status, _) = s.mcp_raw(list, Some("abc123")).await;
    assert_eq!(status, 401, "short token must not authorise");
}

/// Raw tools/call returning the full JSON-RPC body (for denied calls,
/// which `call` would assert on).
async fn raw_call(s: &Server, name: &str, args: Value) -> Value {
    let (_, body) = s
        .mcp_raw(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": args},
            }),
            Some(&s.token.clone()),
        )
        .await;
    body
}

async fn listed_tool_names(s: &Server) -> Vec<String> {
    let (_, body) = s
        .mcp_raw(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}),
            Some(&s.token.clone()),
        )
        .await;
    body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn read_only_mode_hides_and_blocks_mutating_tools() {
    let mut s = Server::spawn_raw(&["[safety]", "read_only = true"]);
    s.wait_health().await;
    let names = listed_tool_names(&s).await;
    assert_eq!(
        names,
        [
            "read_file",
            "list_directory",
            "system_info",
            "get_process_output",
            "search_files",
            "file_stat",
            "list_processes",
            "get_agent_skills",
            "disk_usage"
        ]
    );
    // Mutating calls fail exactly like an unknown tool.
    for (name, args) in [
        ("write_file", json!({"path": "/tmp/x", "content": "y"})),
        ("shell_exec", json!({"command": "echo hi"})),
        ("kill_process", json!({"pid": 12345})),
    ] {
        let body = raw_call(&s, name, args).await;
        assert_eq!(body["error"]["code"], -32602, "{name}: {body}");
        assert_eq!(
            body["error"]["message"],
            format!("Unknown tool: {name}"),
            "{name}: {body}"
        );
    }
    // Reads still work.
    let dir = unique_dir("read-only-ok");
    let file = dir.join("hello.txt");
    std::fs::write(&file, "hello").unwrap();
    let r = s
        .call("read_file", json!({"path": file.to_string_lossy()}))
        .await;
    assert_eq!(sc(&r)["content"], "hello");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tools_allow_and_deny_lists() {
    let mut denied =
        Server::spawn_raw(&["[safety.tools]", "deny = [\"shell_exec\", \"write_file\"]"]);
    denied.wait_health().await;
    let names = listed_tool_names(&denied).await;
    assert_eq!(names.len(), 22);
    assert!(!names.contains(&"shell_exec".to_string()));
    let body = raw_call(&denied, "shell_exec", json!({"command": "echo hi"})).await;
    assert_eq!(body["error"]["code"], -32602);
    assert_eq!(body["error"]["message"], "Unknown tool: shell_exec");

    let mut allowed =
        Server::spawn_raw(&["[safety.tools]", "allow = [\"read_file\", \"system_info\"]"]);
    allowed.wait_health().await;
    assert_eq!(
        listed_tool_names(&allowed).await,
        ["read_file", "system_info"]
    );
    let body = raw_call(&allowed, "list_directory", json!({"path": "/tmp"})).await;
    assert_eq!(body["error"]["code"], -32602);
}

#[tokio::test]
async fn path_policy_deny_allow_and_always_on_read_protection() {
    let work = unique_dir("path-policy-work");
    let secret = work.join("secret");
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::write(secret.join("s.txt"), "secret").unwrap();
    let allow_line = format!("allow = [{:?}]", work.to_string_lossy());
    let deny_line = format!("deny = [{:?}]", secret.to_string_lossy());
    let mut s = Server::spawn_raw(&["[safety.paths]", &allow_line, &deny_line]);
    s.wait_health().await;
    // Inside allow root: write + read fine.
    let ok_file = work.join("ok.txt");
    let r = s
        .call(
            "write_file",
            json!({"path": ok_file.to_string_lossy(), "content": "fine"}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true, "{r}");
    // Deny root inside allow root wins.
    let r = s
        .call(
            "read_file",
            json!({"path": secret.join("s.txt").to_string_lossy()}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "deny root: {r}");
    // Outside allow roots.
    let outside = unique_dir("path-policy-outside").join("x.txt");
    let r = s
        .call(
            "write_file",
            json!({"path": outside.to_string_lossy(), "content": "no"}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "outside allow: {r}");
    assert!(!outside.exists());
    let _ = std::fs::remove_dir_all(&work);

    // Always-on read protection with default config: conf.toml (token)
    // and the state dir cannot be read/listed through the file tools.
    let mut s = Server::spawn_raw(&[]);
    s.wait_health().await;
    let conf = s.config_dir.join("conf.toml");
    let r = s
        .call("read_file", json!({"path": conf.to_string_lossy()}))
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "conf read: {r}");
    assert!(
        !r.to_string().contains(&s.token),
        "token must never leak: {r}"
    );
    let r = s
        .call(
            "list_directory",
            json!({"path": s.state_dir.to_string_lossy()}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "state list: {r}");
}

#[tokio::test]
async fn audit_log_records_calls_denials_and_redacts() {
    let mut s = Server::spawn_raw(&["[safety.tools]", "deny = [\"kill_process\"]"]);
    s.wait_health().await;
    let dir = unique_dir("audit-ok");
    let file = dir.join("a.txt");
    let r = s
        .call(
            "write_file",
            json!({"path": file.to_string_lossy(), "content": "audit-secret-content"}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true);
    let r = s
        .call("read_file", json!({"path": file.to_string_lossy()}))
        .await;
    assert_eq!(sc(&r)["content"], "audit-secret-content");
    // Denied attempt is audited too.
    let body = raw_call(&s, "kill_process", json!({"pid": 4242})).await;
    assert_eq!(body["error"]["code"], -32602);

    let audit = std::fs::read_to_string(s.state_dir.join("audit.log")).unwrap();
    assert!(
        !audit.contains("audit-secret-content"),
        "content logged: {audit}"
    );
    assert!(!audit.contains(&s.token), "token logged: {audit}");
    let entries: Vec<Value> = audit
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Mutating write: intent (ok null) + completion (ok true).
    let writes: Vec<&Value> = entries
        .iter()
        .filter(|e| e["tool"] == "write_file")
        .collect();
    assert_eq!(writes.len(), 2, "{audit}");
    assert_eq!(writes[0]["decision"], "allow");
    assert!(writes[0]["ok"].is_null());
    assert_eq!(writes[1]["ok"], true);
    // Read: single completion entry.
    let reads: Vec<&Value> = entries
        .iter()
        .filter(|e| e["tool"] == "read_file")
        .collect();
    assert_eq!(reads.len(), 1, "{audit}");
    assert_eq!(reads[0]["ok"], true);
    // Denied kill attempt.
    let denied: Vec<&Value> = entries
        .iter()
        .filter(|e| e["tool"] == "kill_process")
        .collect();
    assert_eq!(denied.len(), 1, "{audit}");
    assert_eq!(denied[0]["decision"], "deny");
    assert_eq!(denied[0]["ok"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn status_prints_safety_posture() {
    let config_home = unique_dir("status-posture-config");
    let state_home = unique_dir("status-posture-state");
    let env = cli_env(&config_home, &state_home);
    let (ok, _, _) = run_cli_with_env(&["init"], &env);
    assert!(ok);
    let conf_path = config_home.join("pcms").join("conf.toml");
    let mut conf = std::fs::read_to_string(&conf_path).unwrap();
    conf.push_str(&format!(
        "host = \"127.0.0.1\"\nport = {}\n[safety]\nread_only = true\n",
        free_port()
    ));
    std::fs::write(&conf_path, conf).unwrap();
    let (_, stdout, _) = run_cli_with_env(&["status"], &env);
    assert!(stdout.contains("stopped"), "{stdout}");
    assert!(stdout.contains("safety posture:"), "{stdout}");
    assert!(stdout.contains("read_only=true"), "{stdout}");
    assert!(stdout.contains("tools_visible=9/24"), "{stdout}");
    assert!(stdout.contains("audit=enabled"), "{stdout}");
    let _ = std::fs::remove_dir_all(&config_home);
    let _ = std::fs::remove_dir_all(&state_home);
}

#[tokio::test]
async fn new_file_tools_edit_stat_copy_move_delete() {
    let mut s = Server::spawn_raw(&[]);
    s.wait_health().await;
    let dir = unique_dir("new-file-tools");
    let file = dir.join("note.txt");
    std::fs::write(&file, "hello world\nhello again\n").unwrap();
    let fp = file.to_string_lossy().into_owned();

    // file_stat shape.
    let r = s.call("file_stat", json!({"path": fp})).await;
    assert_eq!(sc(&r)["is_file"], true, "{r}");
    assert_eq!(sc(&r)["is_dir"], false);
    assert_eq!(sc(&r)["is_symlink"], false);
    assert_eq!(sc(&r)["size"], 24);
    assert!(sc(&r)["modified"].as_str().is_some());
    assert!(sc(&r)["mode"].as_u64().is_some(), "unix mode: {r}");
    let r = s
        .call(
            "file_stat",
            json!({"path": dir.join("missing").to_string_lossy()}),
        )
        .await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("Not found"),
        "{r}"
    );

    // edit_file: ambiguous (2 matches) and absent (0) both refuse,
    // file unchanged; unique match edits atomically.
    let r = s
        .call(
            "edit_file",
            json!({"path": fp, "old_text": "hello", "new_text": "bye"}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().unwrap().contains("2 times"), "{r}");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "hello world\nhello again\n"
    );
    let r = s
        .call(
            "edit_file",
            json!({"path": fp, "old_text": "absent", "new_text": "x"}),
        )
        .await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("0 matches"),
        "{r}"
    );
    let r = s
        .call(
            "edit_file",
            json!({"path": fp, "old_text": "world", "new_text": "there"}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true, "{r}");
    assert_eq!(sc(&r)["replacements"], 1);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "hello there\nhello again\n"
    );
    // No temp files left behind by the atomic write.
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".pcms-tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp leftovers: {leftovers:?}");

    // copy_file: copy, overwrite refusal, overwrite=true, dir refusal.
    let copy = dir.join("sub/copy.txt");
    let cp = copy.to_string_lossy().into_owned();
    let r = s.call("copy_file", json!({"src": fp, "dst": cp})).await;
    assert_eq!(sc(&r)["success"], true, "{r}");
    assert_eq!(
        std::fs::read_to_string(&copy).unwrap(),
        "hello there\nhello again\n"
    );
    let r = s.call("copy_file", json!({"src": fp, "dst": cp})).await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("already exists"),
        "{r}"
    );
    std::fs::write(&file, "changed\n").unwrap();
    let r = s
        .call(
            "copy_file",
            json!({"src": fp, "dst": cp, "overwrite": true}),
        )
        .await;
    assert_eq!(sc(&r)["success"], true, "{r}");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "changed\n");
    let r = s
        .call(
            "copy_file",
            json!({"src": dir.to_string_lossy(), "dst": dir.join("x").to_string_lossy()}),
        )
        .await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("directory"),
        "{r}"
    );

    // move_file: rename, overwrite refusal.
    let moved = dir.join("moved.txt");
    let mp = moved.to_string_lossy().into_owned();
    let r = s.call("move_file", json!({"src": cp, "dst": mp})).await;
    assert_eq!(sc(&r)["success"], true, "{r}");
    assert!(!copy.exists() && moved.exists());
    let r = s.call("move_file", json!({"src": fp, "dst": mp})).await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("already exists"),
        "{r}"
    );
    assert!(file.exists(), "refused move must not delete src");

    // delete_file: file, dir without recursive refused, recursive ok,
    // protected config refused.
    let r = s.call("delete_file", json!({"path": mp})).await;
    assert_eq!(sc(&r)["deleted"], "file", "{r}");
    assert!(!moved.exists());
    let tree = dir.join("tree");
    std::fs::create_dir_all(tree.join("inner")).unwrap();
    std::fs::write(tree.join("inner/f.txt"), "x").unwrap();
    let r = s
        .call("delete_file", json!({"path": tree.to_string_lossy()}))
        .await;
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("recursive=true"),
        "{r}"
    );
    assert!(tree.exists());
    let r = s
        .call(
            "delete_file",
            json!({"path": tree.to_string_lossy(), "recursive": true}),
        )
        .await;
    assert_eq!(sc(&r)["deleted"], "dir", "{r}");
    assert!(!tree.exists());
    let conf = s.config_dir.join("conf.toml");
    let r = s
        .call(
            "delete_file",
            json!({"path": conf.to_string_lossy(), "recursive": true}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "conf delete: {r}");
    assert!(conf.exists());
    let r = s
        .call(
            "delete_file",
            json!({"path": s.state_dir.to_string_lossy(), "recursive": true}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "state delete: {r}");
    assert!(s.state_dir.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn search_files_and_list_pagination() {
    let mut s = Server::spawn_raw(&[]);
    s.wait_health().await;
    let dir = unique_dir("search-files");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("alpha.txt"), "needle one\n").unwrap();
    std::fs::write(dir.join("beta.txt"), "nothing here\n").unwrap();
    std::fs::write(dir.join("sub/alpha-two.log"), "needle two\n").unwrap();
    std::fs::write(dir.join("gamma.log"), "needle three\n").unwrap();
    let dp = dir.to_string_lossy().into_owned();

    // Name substring search, recursive, sorted.
    let r = s
        .call("search_files", json!({"path": dp, "pattern": "alpha"}))
        .await;
    assert_eq!(sc(&r)["total"], 2, "{r}");
    assert_eq!(sc(&r)["count"], 2);
    assert_eq!(sc(&r)["truncated"], false);
    assert!(sc(&r)["next_offset"].is_null());
    // Content search with empty pattern matches by content only.
    let r = s
        .call(
            "search_files",
            json!({"path": dp, "pattern": "", "content": "needle"}),
        )
        .await;
    assert_eq!(sc(&r)["total"], 3, "{r}");
    // Name AND content.
    let r = s
        .call(
            "search_files",
            json!({"path": dp, "pattern": "alpha", "content": "two"}),
        )
        .await;
    assert_eq!(sc(&r)["total"], 1, "{r}");
    assert_eq!(sc(&r)["entries"][0]["matched"], json!(["name", "content"]));
    // Pagination: limit 2 of 3 content matches, then the rest.
    let r = s
        .call(
            "search_files",
            json!({"path": dp, "pattern": "", "content": "needle", "limit": 2}),
        )
        .await;
    assert_eq!(sc(&r)["count"], 2, "{r}");
    assert_eq!(sc(&r)["next_offset"], 2);
    let r = s
        .call(
            "search_files",
            json!({"path": dp, "pattern": "", "content": "needle", "limit": 2, "offset": 2}),
        )
        .await;
    assert_eq!(sc(&r)["count"], 1, "{r}");
    assert!(sc(&r)["next_offset"].is_null());
    // Invalid pagination and empty pattern+content are errors.
    let r = s
        .call(
            "search_files",
            json!({"path": dp, "pattern": "a", "limit": 1001}),
        )
        .await;
    assert!(sc(&r)["error"].as_str().unwrap().contains("limit"), "{r}");
    let r = s
        .call("search_files", json!({"path": dp, "pattern": ""}))
        .await;
    assert!(sc(&r)["error"].as_str().is_some(), "{r}");

    // list_directory pagination fields (additive).
    let r = s
        .call("list_directory", json!({"path": dp, "limit": 2}))
        .await;
    assert_eq!(sc(&r)["count"], 2, "{r}");
    assert_eq!(sc(&r)["total"], 4);
    assert_eq!(sc(&r)["next_offset"], 2);
    assert_eq!(sc(&r)["truncated"], false);
    let r = s
        .call(
            "list_directory",
            json!({"path": dp, "limit": 2, "offset": 2}),
        )
        .await;
    assert_eq!(sc(&r)["count"], 2, "{r}");
    assert!(sc(&r)["next_offset"].is_null());
    // No limit: previous shape still works, total == count.
    let r = s.call("list_directory", json!({"path": dp})).await;
    assert_eq!(sc(&r)["count"], 4, "{r}");
    assert_eq!(sc(&r)["total"], 4);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_processes_and_disk_usage_shapes() {
    let mut s = Server::spawn_raw(&[]);
    s.wait_health().await;
    let r = s.call("list_processes", json!({"limit": 5})).await;
    assert_eq!(sc(&r)["count"], 5, "{r}");
    assert!(sc(&r)["total"].as_u64().unwrap() >= 5);
    assert_eq!(sc(&r)["next_offset"], 5);
    let procs = sc(&r)["processes"].as_array().unwrap();
    let pids: Vec<u64> = procs.iter().map(|p| p["pid"].as_u64().unwrap()).collect();
    let mut sorted = pids.clone();
    sorted.sort_unstable();
    assert_eq!(pids, sorted, "sorted by pid");
    for p in procs {
        assert!(p["name"].as_str().is_some(), "{p}");
        assert!(p["cpu_percent"].as_f64().is_some(), "{p}");
        assert!(p["memory_bytes"].as_u64().is_some(), "{p}");
        assert!(p["start_time"].as_u64().is_some(), "{p}");
    }
    let r = s.call("list_processes", json!({"limit": 1001})).await;
    assert!(sc(&r)["error"].as_str().unwrap().contains("limit"), "{r}");

    let dir = unique_dir("disk-usage");
    let r = s
        .call("disk_usage", json!({"path": dir.to_string_lossy()}))
        .await;
    let disks = sc(&r)["disks"].as_array().unwrap();
    assert_eq!(disks.len(), 1, "{r}");
    assert!(disks[0]["total_bytes"].as_u64().unwrap() > 0);
    assert!(
        disks[0]["available_bytes"].as_u64().unwrap() <= disks[0]["total_bytes"].as_u64().unwrap()
    );
    assert!(disks[0]["mount_point"].as_str().is_some());
    let r = s.call("disk_usage", json!({})).await;
    assert!(!sc(&r)["disks"].as_array().unwrap().is_empty(), "{r}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_only_mode_allows_new_reads_blocks_new_writes() {
    let mut s = Server::spawn_raw(&["[safety]", "read_only = true"]);
    s.wait_health().await;
    let dir = unique_dir("read-only-new-tools");
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    let dp = dir.to_string_lossy().into_owned();
    // New read tools work in read-only mode.
    let r = s
        .call("search_files", json!({"path": dp, "pattern": "a.txt"}))
        .await;
    assert_eq!(sc(&r)["total"], 1, "{r}");
    let r = s
        .call(
            "file_stat",
            json!({"path": dir.join("a.txt").to_string_lossy()}),
        )
        .await;
    assert_eq!(sc(&r)["is_file"], true, "{r}");
    let r = s.call("list_processes", json!({"limit": 1})).await;
    assert_eq!(sc(&r)["count"], 1, "{r}");
    let r = s.call("disk_usage", json!({"path": dp})).await;
    assert_eq!(sc(&r)["disks"].as_array().unwrap().len(), 1, "{r}");
    // New mutating tools fail like unknown tools.
    for (name, args) in [
        (
            "edit_file",
            json!({"path": dir.join("a.txt").to_string_lossy(), "old_text": "hello", "new_text": "bye"}),
        ),
        (
            "copy_file",
            json!({"src": dir.join("a.txt").to_string_lossy(), "dst": dir.join("b.txt").to_string_lossy()}),
        ),
        (
            "move_file",
            json!({"src": dir.join("a.txt").to_string_lossy(), "dst": dir.join("b.txt").to_string_lossy()}),
        ),
        (
            "delete_file",
            json!({"path": dir.join("a.txt").to_string_lossy()}),
        ),
    ] {
        let body = raw_call(&s, name, args).await;
        assert_eq!(body["error"]["code"], -32602, "{name}: {body}");
        assert_eq!(
            body["error"]["message"],
            format!("Unknown tool: {name}"),
            "{name}: {body}"
        );
    }
    assert!(dir.join("a.txt").exists());
    assert!(!dir.join("b.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gui_is_a_separate_binary_and_cli_help_is_unchanged() {
    let gui = Path::new(env!("CARGO_BIN_EXE_pcms-gui"));
    assert!(
        gui.is_file(),
        "pcms-gui binary should be built: {}",
        gui.display()
    );
    assert_ne!(gui, Path::new(bin()));

    let output = Command::new(bin())
        .arg("--help")
        .output()
        .expect("run pcms --help");
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("start"), "CLI help should keep start: {help}");
    assert!(
        !help
            .lines()
            .any(|line| line.trim_start().starts_with("gui")),
        "pcms CLI must not gain a gui subcommand: {help}"
    );

    // pcms-gui --help/--version print and exit 0 without opening a
    // window (this test has no display); unknown args exit 2.
    for flag in ["--help", "-h"] {
        let output = Command::new(gui)
            .arg(flag)
            .output()
            .expect("run pcms-gui help");
        assert!(output.status.success(), "pcms-gui {flag}: {output:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("Power Control Manager"), "{text}");
        assert!(text.contains("Usage: pcms-gui"), "{text}");
    }
    for flag in ["--version", "-V"] {
        let output = Command::new(gui)
            .arg(flag)
            .output()
            .expect("run pcms-gui version");
        assert!(output.status.success(), "pcms-gui {flag}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("pcms-gui {}", env!("CARGO_PKG_VERSION"))
        );
    }
    let output = Command::new(gui)
        .arg("--bogus")
        .output()
        .expect("run pcms-gui unknown arg");
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unrecognized argument '--bogus'"),
        "{stderr}"
    );
    assert!(stderr.contains("Usage: pcms-gui"), "{stderr}");
}
