//! Stress / concurrency / soak tests, all bounded:
//! - 16 clients × 25 mixed safe calls = 400 requests, all 200,
//!   inside a 60 s overall timeout.
//! - Concurrent start/get/kill-unknown registry races (finite
//!   `sleep` jobs only; unknown PIDs are refused, never signalled).
//! - Token rotation under load: old token ends 401, new token 200,
//!   no 5xx observed.
//! - In-process soak: 100 warmup + 1000 mixed `handle_raw` calls,
//!   with fd / RSS / state-file-count stability checks on Linux.
//! - Real-binary soak: `#[ignore]`d, manual command in TESTING.md.
//!
//! Every server is the real binary on a free loopback port with
//! temp XDG homes (see `tests/common`); production is never touched.

mod common;

use common::Server;
use pcms::mcp::handle_raw;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 16 concurrent clients × 25 mixed safe calls each = 400 requests.
/// Mixed = ping, tools/list, read_file / list_directory / file_stat
/// on a scratch file. All must answer 200 with no JSON-RPC error.
#[tokio::test]
async fn sixteen_clients_mixed_safe_calls() {
    let mut server = Server::spawn_raw(&[]);
    server.wait_health().await;
    let scratch_file = server.config_home.join("stress.txt");
    std::fs::write(&scratch_file, "stress payload\n").unwrap();
    let scratch_s = scratch_file.to_string_lossy().into_owned();
    let dir_s = server.config_home.to_string_lossy().into_owned();
    let url = server.url("/mcp");
    let token = server.token.clone();

    let work = async {
        let mut tasks = Vec::new();
        for client_id in 0..16 {
            let url = url.clone();
            let token = token.clone();
            let scratch_s = scratch_s.clone();
            let dir_s = dir_s.clone();
            tasks.push(tokio::spawn(async move {
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(30))
                    .build()
                    .unwrap();
                for i in 0..25 {
                    let body = match (client_id + i) % 5 {
                        0 => json!({"jsonrpc": "2.0", "id": i, "method": "ping"}),
                        1 => json!({"jsonrpc": "2.0", "id": i, "method": "tools/list"}),
                        2 => json!({
                            "jsonrpc": "2.0", "id": i, "method": "tools/call",
                            "params": {"name": "read_file",
                                       "arguments": {"path": scratch_s}},
                        }),
                        3 => json!({
                            "jsonrpc": "2.0", "id": i, "method": "tools/call",
                            "params": {"name": "list_directory",
                                       "arguments": {"path": dir_s}},
                        }),
                        _ => json!({
                            "jsonrpc": "2.0", "id": i, "method": "tools/call",
                            "params": {"name": "file_stat",
                                       "arguments": {"path": scratch_s}},
                        }),
                    };
                    let resp = client
                        .post(&url)
                        .header("Authorization", format!("Bearer {token}"))
                        .json(&body)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(resp.status(), 200, "client {client_id} call {i}");
                    let value: Value = resp.json().await.unwrap();
                    assert_eq!(value["jsonrpc"], "2.0");
                    assert!(
                        value.get("error").is_none(),
                        "client {client_id} call {i}: {value}"
                    );
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(60), work)
        .await
        .expect("400 mixed calls must finish within 60 s");
}

/// Concurrent registry races: 8 jobs started at once (finite
/// `sleep 2`, allowlisted), output polled concurrently, and
/// kill-unknown attempts interleaved. Starts must all succeed with
/// distinct PIDs; unknown kills must be refused; no 5xx.
#[tokio::test]
async fn concurrent_start_get_kill_unknown() {
    let mut server = Server::spawn_raw(&[]);
    server.wait_health().await;
    let server = Arc::new(server);

    let work = async {
        let mut starts = Vec::new();
        for _ in 0..8 {
            let server = server.clone();
            starts.push(tokio::spawn(async move {
                server
                    .call_raw("start_process", json!({"command": "sleep 2"}))
                    .await
            }));
        }
        let mut pids = Vec::new();
        for start in starts {
            let (status, body) = start.await.unwrap();
            assert_eq!(status, 200, "{body}");
            let pid = body["result"]["structuredContent"]["pid"]
                .as_i64()
                .unwrap_or_else(|| panic!("start_process result: {body}"));
            pids.push(pid);
        }
        let mut sorted = pids.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), pids.len(), "PIDs must be distinct: {pids:?}");

        // Poll every job and attempt unknown kills concurrently.
        let mut polls = Vec::new();
        for pid in &pids {
            let server_poll = server.clone();
            let pid = *pid;
            polls.push(tokio::spawn(async move {
                let (status, body) = server_poll
                    .call_raw("get_process_output", json!({"pid": pid}))
                    .await;
                assert_eq!(status, 200, "{body}");
                assert!(body.get("error").is_none(), "{body}");
            }));
            let server = server.clone();
            polls.push(tokio::spawn(async move {
                let (status, body) = server
                    .call_raw("kill_process", json!({"pid": 999_999_999}))
                    .await;
                assert_eq!(status, 200, "{body}");
                // Refused (error dict or isError), never signalled.
                let result = &body["result"];
                assert!(
                    result["isError"] == json!(true)
                        || result["structuredContent"].get("error").is_some(),
                    "kill-unknown must be refused: {body}"
                );
            }));
        }
        for poll in polls {
            poll.await.unwrap();
        }

        // Clean up the tracked jobs (they also self-terminate in 2 s).
        for pid in &pids {
            let (status, _) = server.call_raw("kill_process", json!({"pid": pid})).await;
            assert_eq!(status, 200);
        }
    };
    tokio::time::timeout(Duration::from_secs(60), work)
        .await
        .expect("registry race test must finish within 60 s");
}

/// Token rotation under load: background clients ping with the old
/// token while the config file's token is rotated (the server's
/// config watcher picks it up, as on Windows). No 5xx may be
/// observed; afterwards the new token works (200) and the old is
/// rejected (401).
#[tokio::test]
async fn token_rotation_under_load() {
    let mut server = Server::spawn_raw(&[]);
    server.wait_health().await;
    let old_token = server.token.clone();
    let new_token = common::random_token();
    let url = server.url("/mcp");

    let stop = Arc::new(AtomicBool::new(false));
    let statuses = Arc::new(Mutex::new(Vec::<u16>::new()));
    let mut loaders = Vec::new();
    for _ in 0..4 {
        let stop = stop.clone();
        let statuses = statuses.clone();
        let url = url.clone();
        let old_token = old_token.clone();
        loaders.push(tokio::spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(resp) = client
                    .post(&url)
                    .header("Authorization", format!("Bearer {old_token}"))
                    .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
                    .send()
                    .await
                {
                    statuses.lock().unwrap().push(resp.status().as_u16());
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }));
    }

    // Let load run briefly, then rotate the token in the file.
    tokio::time::sleep(Duration::from_millis(500)).await;
    pcms::config::rotate_token_in_file(&server.config_dir.join("conf.toml"), &new_token).unwrap();

    // Wait for the watcher (2 s poll) to swap: new token answers 200.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (status, _) = server
            .mcp_raw(
                json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
                Some(&new_token),
            )
            .await;
        if status == 200 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "new token never became valid (last status {status})"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for loader in loaders {
        loader.await.unwrap();
    }

    let observed = statuses.lock().unwrap().clone();
    assert!(!observed.is_empty(), "loaders made no requests");
    assert!(
        observed.iter().all(|s| *s < 500),
        "5xx observed during rotation: {observed:?}"
    );

    // A success clears the failed-auth bucket, then the old token
    // must be a clean 401 (not 429 from loader failures).
    let (status, _) = server
        .mcp_raw(
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
            Some(&new_token),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = server
        .mcp_raw(
            json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
            Some(&old_token),
        )
        .await;
    assert_eq!(status, 401, "old token must be rejected after rotation");
}

#[cfg(target_os = "linux")]
fn fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|d| d.count())
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn vm_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse().ok())
        })
        .unwrap_or(0)
}

fn state_file_count(root: &std::path::Path) -> usize {
    fn walk(dir: &std::path::Path) -> usize {
        let mut n = 0;
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    n += walk(&path);
                } else {
                    n += 1;
                }
            }
        }
        n
    }
    walk(&root.join("state"))
}

/// In-process soak: 100 warmup + 1000 mixed calls, all succeed;
/// on Linux the fd count, RSS, and state-file count stay stable
/// (the audit log grows in size, not in file count).
#[tokio::test]
async fn in_process_soak_1000_mixed_calls() {
    let (state, root) = common::make_state("soak");
    let scratch_file = root.join("soak.txt");
    std::fs::write(&scratch_file, "soak payload\n").unwrap();
    let scratch_s = scratch_file.to_string_lossy().into_owned();
    let root_s = root.to_string_lossy().into_owned();

    let bodies: Vec<Vec<u8>> = vec![
        br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_vec(),
        br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#.to_vec(),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "read_file", "arguments": {"path": scratch_s}},
        }))
        .unwrap(),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "list_directory", "arguments": {"path": root_s}},
        }))
        .unwrap(),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "file_stat", "arguments": {"path": scratch_s}},
        }))
        .unwrap(),
    ];

    for i in 0..100 {
        let (status, _) = handle_raw(&bodies[i % bodies.len()], &state).await;
        assert_eq!(status, 200, "warmup call {i}");
    }
    // Other tests in this binary run in parallel and open sockets /
    // files of their own, so a single fd sample races them. Take
    // the minimum of several samples: a real leak raises every
    // sample, a neighbour's transient socket does not.
    #[cfg(target_os = "linux")]
    let (fds_before, rss_before) = {
        let mut fds = usize::MAX;
        for _ in 0..5 {
            fds = fds.min(fd_count());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        (fds, vm_rss_kib())
    };
    let files_before = state_file_count(&root);

    for i in 0..1000 {
        let (status, body) = handle_raw(&bodies[i % bodies.len()], &state).await;
        assert_eq!(status, 200, "soak call {i}: {body:?}");
        let body = body.expect("soak response body");
        assert!(body.get("error").is_none(), "soak call {i}: {body}");
    }

    assert_eq!(
        state_file_count(&root),
        files_before,
        "state file count must be stable across the soak"
    );
    #[cfg(target_os = "linux")]
    {
        let mut fds_after = usize::MAX;
        for _ in 0..5 {
            fds_after = fds_after.min(fd_count());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            fds_after <= fds_before + 8,
            "fd leak: {fds_before} -> {fds_after}"
        );
        let rss_after = vm_rss_kib();
        assert!(
            rss_after <= rss_before + 50 * 1024,
            "RSS grew by more than 50 MiB: {rss_before} KiB -> {rss_after} KiB"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Real-binary soak (manual): 1000 sequential pings against a
/// spawned server. Ignored by default so the normal gate stays
/// fast; run it with the command in TESTING.md.
#[tokio::test]
#[ignore = "manual soak; see TESTING.md"]
async fn real_binary_soak_1000_pings() {
    let mut server = Server::spawn_raw(&[]);
    server.wait_health().await;
    let client = server.client();
    let url = server.url("/mcp");
    for i in 0..1000 {
        let resp = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", server.token))
            .json(&json!({"jsonrpc": "2.0", "id": i, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "ping {i}");
    }
}
