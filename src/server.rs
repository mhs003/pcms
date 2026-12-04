//! HTTP server assembly + listener rebind loop (spec §9).
//!
//! Routes: `GET /health` (unauthenticated, exact path only) and
//! `POST /mcp`. Auth middleware wraps everything; `/health` is exempt
//! inside the middleware (exact path match, so `/health/` is NOT exempt).
//!
//! DECISION (spec §13 item 18): `/health` is served on GET only. The Python
//! route is registered with no method restriction (Starlette would also
//! answer POST), but GET-only is the documented contract and the health
//! probe's contract; nothing in the tests pins POST /health.
//!
//! All blocking work runs on `spawn_blocking` (never on the async runtime);
//! the five UI tools serialise on a single async `Mutex` (`ui_lock`),
//! shared via [`AppState`] and held only for the input action in wave 2.
//!
//! Listener rebind loop (spec §9 item 5): a bind/accept `io::Error`
//! (OSError) does NOT exit the process — log, sleep the next delay in
//! `(2, 5, 10, 30, 60)` s (index capped at 60 s), rebind; the index resets
//! after a run lasting ≥ 300 s. A clean shutdown (SIGTERM/SIGINT) exits 0.
//!
//! Token reload: two triggers, one mechanism. `pcms rotate-token`
//! rewrites the `token` line in `conf.toml`; the server then re-reads
//! the token from the file and swaps it in the [`Redactor`] (the live
//! token store — see [`AppState`]). On Unix the fast path is SIGHUP
//! (a background task listens for it); on every platform, including
//! Windows where SIGHUP does not exist, a background task polls
//! `conf.toml`'s mtime every 2 s and reloads on change — so rotation
//! lands within ~2 s with no restart and no signal. The listener, the
//! registry, and in-flight requests are untouched. Only the token is
//! reloaded — host, port, caps, and the allowlist still require a
//! restart. A reload that fails (missing or malformed file, empty
//! token) is logged and the old token keeps serving. SIGTERM/SIGINT
//! still shut the server down cleanly.

use crate::auth;
use crate::config::Config;
use crate::mcp;
use crate::process_registry::ProcessRegistry;
use crate::redact::Redactor;
use crate::{SERVER_NAME, VERSION};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

/// Shared state: config, redactor, the UI serialisation lock, and the
/// process registry (guarded by an async mutex; all registry mutation
/// happens under it, matching Python's single `_procs_lock`).
///
/// The `config` is the startup snapshot: the live bearer token is NOT
/// read from it at request time. It lives in the redactor (which must
/// hold it to redact it), and the reload tasks (SIGHUP on Unix, the
/// config-file watcher on every platform) swap it there — see [`run`].
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub redactor: Arc<Redactor>,
    pub ui_lock: Arc<tokio::sync::Mutex<()>>,
    pub registry: Arc<tokio::sync::Mutex<ProcessRegistry>>,
    /// Per-IP failed-auth limiter (see [`auth::FailedAuthLimiter`]).
    pub auth_limiter: Arc<auth::FailedAuthLimiter>,
    /// Bounds concurrently handled requests (`max_concurrent_requests`);
    /// `/health` never takes a permit.
    pub request_semaphore: Arc<tokio::sync::Semaphore>,
    /// JSONL audit log (`[safety.audit]`, see `crate::audit`).
    pub audit: Arc<crate::audit::AuditLog>,
    /// Provisioned public-tunnel hostname, once known. Added to a
    /// configured Host allowlist (see
    /// `crate::tunnel::effective_allowed_hosts`); never turns the
    /// allowlist on by itself.
    pub tunnel_hostname: Arc<std::sync::RwLock<Option<String>>>,
}

impl AppState {
    pub fn new(config: Arc<Config>, redactor: Arc<Redactor>) -> Self {
        let registry = ProcessRegistry::load(&config.state_dir);
        let auth_limiter = Arc::new(auth::FailedAuthLimiter::new(
            config.auth_failure_limit,
            auth::AUTH_FAILURE_WINDOW,
        ));
        // A limit of 0 would refuse every request; clamp to 1.
        let request_semaphore = Arc::new(tokio::sync::Semaphore::new(
            config.max_concurrent_requests.max(1),
        ));
        let audit = Arc::new(crate::audit::AuditLog::new(
            &config.audit_file(),
            config.safety.audit.enabled,
        ));
        // Seed from a previously provisioned identity so the Host
        // allowlist accepts the tunnel hostname from the first
        // request; the tunnel task refreshes it after provisioning.
        let tunnel_hostname = if config.tunnel.enabled {
            crate::tunnel::identity_hostname(&config)
        } else {
            None
        };
        Self {
            tunnel_hostname: Arc::new(std::sync::RwLock::new(tunnel_hostname)),
            config,
            redactor,
            audit,
            ui_lock: Arc::new(tokio::sync::Mutex::new(())),
            registry: Arc::new(tokio::sync::Mutex::new(registry)),
            auth_limiter,
            request_semaphore,
        }
    }
}

async fn health() -> Json<Value> {
    Json(serde_json::json!({
        "status": "ok",
        "server": SERVER_NAME,
        "version": VERSION,
    }))
}

async fn mcp_handler(State(state): State<AppState>, body: Bytes) -> Response {
    let (status, json_body) = mcp::handle_raw(&body, &state).await;
    match json_body {
        Some(v) => (
            StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
            Json(v),
        )
            .into_response(),
        None => StatusCode::from_u16(status)
            .unwrap_or(StatusCode::ACCEPTED)
            .into_response(),
    }
}

async fn auth_middleware(
    State(state): State<AppState>,
    req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    // /health bypasses the limiter and the concurrency semaphore
    // entirely, so liveness probes answer even under load or attack.
    if path == "/health" {
        return next.run(req).await;
    }
    // Client IP for the failed-auth bucket. Without connect info
    // (not expected from the real listener) all clients share the
    // unspecified-address bucket.
    let ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    // Pre-check: an IP at the failure limit is refused with 429
    // without an auth check (so even the correct token waits out the
    // window).
    if state.auth_limiter.check(ip, Instant::now()) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(
                "retry-after",
                auth::AUTH_FAILURE_WINDOW.as_secs().to_string(),
            )],
            Json(serde_json::json!({
                "error": "Too many failed authentication attempts"
            })),
        )
            .into_response();
    }
    // The LIVE token, not the startup snapshot in `state.config.token`:
    // `pcms rotate-token` swaps it here via SIGHUP, so the next request
    // after a rotation is authorised against the new token.
    let token = state.redactor.token();
    let tunnel_hostname = if state.config.tunnel.enabled {
        state
            .tunnel_hostname
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    } else {
        None
    };
    let allowed_hosts = crate::tunnel::effective_allowed_hosts(
        &state.config.allowed_hosts,
        tunnel_hostname.as_deref(),
    );
    match auth::authorize(&path, req.headers(), &token, &allowed_hosts) {
        Ok(()) => {
            state.auth_limiter.record_success(ip);
            // Concurrency bound, taken only after auth so unauthenticated
            // floods cannot starve legitimate requests of permits.
            match state.request_semaphore.clone().try_acquire_owned() {
                Ok(_permit) => next.run(req).await,
                Err(_) => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("retry-after", "1".to_string())],
                    Json(serde_json::json!({"error": "Server busy"})),
                )
                    .into_response(),
            }
        }
        Err(f) => {
            // Only credential failures count toward the limit; an
            // InvalidHost rejection means the token was correct.
            if f == auth::AuthFailure::Unauthorized {
                state.auth_limiter.record_failure(ip, Instant::now());
            }
            (f.status(), Json(f.body())).into_response()
        }
    }
}

pub fn build_app(state: AppState) -> Router {
    // Request-body cap, derived from the write cap so a base64
    // write_file payload at max_write_bytes still fits (base64 inflates
    // by 4/3, plus 1 MiB of JSON slack), with a 64 MiB floor. Axum's
    // Bytes extractor answers 413 past this; auth middleware is the
    // outer layer, so an unauthenticated oversize body still gets 401.
    let body_limit = (state.config.max_write_bytes.saturating_mul(4) / 3)
        .saturating_add(1024 * 1024)
        .max(64 * 1024 * 1024);
    let body_limit = usize::try_from(body_limit).unwrap_or(usize::MAX);
    Router::new()
        .route("/health", get(health))
        .route("/mcp", post(mcp_handler))
        .with_state(state.clone())
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(middleware::from_fn_with_state(state, auth_middleware))
}

/// Future that resolves on SIGTERM or SIGINT (Ctrl-C). Unix listens for
/// both signals; Windows only has Ctrl-C here.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
        tokio::select! {
            _ = term.recv() => {},
            _ = int.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.ok();
    }
}

const REBIND_BACKOFF: &[u64] = &[2, 5, 10, 30, 60];
const REBIND_LONG_RUN_SECS: u64 = 300;

/// Serve forever (until a clean shutdown signal), rebinding on transient
/// `io::Error`s with backoff. Returns `Ok` on clean shutdown, or `Err`
/// (without ever echoing the token) when the configured token is below
/// the minimum length — defence in depth behind the CLI's check.
pub async fn run(state: AppState) -> Result<(), String> {
    if !crate::config::token_acceptable(&state.redactor.token()) {
        return Err(format!(
            "ERROR: token in {} is missing or too short (minimum {} characters). Generate a real one:\n   openssl rand -hex 32",
            state.config.config_path().display(),
            crate::config::MIN_TOKEN_LEN
        ));
    }
    let host = state.config.host.clone();
    let port = state.config.port;
    tracing::info!("{SERVER_NAME} v{VERSION} starting on {host}:{port}");
    tracing::info!("{}", crate::safety::posture_summary(&state.config));
    // Portable reload: the config-file watcher (2 s mtime poll) is
    // what makes rotation work on Windows, where SIGHUP does not
    // exist; on Unix the SIGHUP listener below is the fast path and
    // this is the backstop. (Detached: dropping a JoinHandle does not
    // stop the task.)
    std::mem::drop(tokio::spawn(watch_config_mtime(state.clone())));
    // Background-process caps watcher ([safety.process] disk/TTL),
    // plus a one-off startup sweep of orphaned job output files
    // (pcms-*.out/err.txt in the temp dir, older than the TTL, not
    // in the registry — left by a crashed server).
    std::mem::drop(tokio::spawn(crate::tools::process::watch_process_caps(
        state.clone(),
    )));
    {
        let registered: std::collections::HashSet<std::path::PathBuf> = {
            let reg = state.registry.lock().await;
            reg.entries
                .values()
                .flat_map(|e| {
                    [
                        std::path::PathBuf::from(&e.stdout_path),
                        std::path::PathBuf::from(&e.stderr_path),
                    ]
                })
                .collect()
        };
        let ttl = state.config.safety.process.ttl_secs;
        std::mem::drop(tokio::task::spawn_blocking(move || {
            let n = crate::tools::process::sweep_orphan_outputs(
                &std::env::temp_dir(),
                &registered,
                ttl,
                std::time::SystemTime::now(),
            );
            if n > 0 {
                tracing::info!("startup orphan sweep removed {n} stale job output file(s)");
            }
        }));
    }
    // SIGHUP reload: `pcms rotate-token` rewrites conf.toml, then
    // signals this process; the task swaps the live token without
    // touching the listener or the registry.
    #[cfg(unix)]
    std::mem::drop(tokio::spawn(reload_token_on_sighup(state.clone())));
    // Optional public tunnel (`[tunnel] enabled`): detached task,
    // failure-isolated from the local listener (see `crate::tunnel`).
    crate::tunnel::spawn(
        state.config.clone(),
        state.tunnel_hostname.clone(),
        state.redactor.clone(),
    );
    let mut backoff_idx = 0usize;
    loop {
        let started = Instant::now();
        let listener = match TcpListener::bind((host.as_str(), port)).await {
            Ok(l) => l,
            Err(e) => {
                bind_failed(&state, e, &mut backoff_idx, started).await;
                continue;
            }
        };
        let app = build_app(state.clone());
        let serve = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal());
        match serve.await {
            Ok(()) => {
                // Clean shutdown (SIGTERM/SIGINT): exit 0, no rebind.
                tracing::info!("{SERVER_NAME} shutting down cleanly");
                return Ok(());
            }
            Err(e) => {
                bind_failed(&state, e, &mut backoff_idx, started).await;
                continue;
            }
        }
    }
}

async fn bind_failed(
    state: &AppState,
    e: std::io::Error,
    backoff_idx: &mut usize,
    started: Instant,
) {
    let uptime = started.elapsed().as_secs();
    if uptime >= REBIND_LONG_RUN_SECS {
        *backoff_idx = 0;
    }
    let delay = REBIND_BACKOFF[(*backoff_idx).min(REBIND_BACKOFF.len() - 1)];
    let msg = state.redactor.safe_error("OSError", &e.to_string());
    tracing::error!("Listener died ({msg}); rebinding in {delay}s");
    tokio::time::sleep(Duration::from_secs(delay)).await;
    *backoff_idx += 1;
}

/// Re-read the token from the config file and swap it into the live
/// token store (the [`Redactor`]). Failures are logged and the old
/// token keeps serving; the token itself is never logged. `source`
/// names the trigger ("SIGHUP" or "config watch") for the log line.
/// Idempotent: reloading the same token twice swaps in the same value.
fn reload_token(state: &AppState, source: &str) {
    match crate::config::load_from(
        &state.config.config_path(),
        &state.config.config_dir,
        &state.config.state_dir,
        &state.config.home_dir,
    ) {
        Ok(cfg) if crate::config::token_acceptable(&cfg.token) => {
            state.redactor.set_token(&cfg.token);
            tracing::info!("token reloaded ({source}); new token in effect");
        }
        Ok(_) => {
            tracing::error!(
                "{source} reload ignored: token is empty or too short in the config file; keeping the current token"
            );
        }
        Err(e) => {
            let msg = state.redactor.sanitize_log(&e);
            tracing::error!("{source} reload failed: {msg}; keeping the current token");
        }
    }
}

/// How often the config-file watcher polls `conf.toml`'s mtime (see
/// [`watch_config_mtime`]). Two seconds: fast enough that a rotation
/// is picked up promptly, slow enough that polling a tiny file is
/// negligible.
const CONFIG_WATCH_INTERVAL_SECS: u64 = 2;

/// Modification time of `path`, or `None` when it cannot be read
/// (missing file, permission error, or a clock that reports no mtime).
/// A single `stat` call — no file contents are read here.
fn fs_mtime(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Background task: poll `conf.toml`'s modification time and reload
/// the token whenever it changes. This is the PORTABLE reload trigger:
/// SIGHUP does not exist on Windows, so the watcher is what makes
/// `pcms rotate-token` work there — the server picks the new token up
/// within one poll interval (~2 s) with no restart and no signal. On
/// Unix the SIGHUP listener (see [`reload_token_on_sighup`]) is the
/// fast path and this is the backstop; both call [`reload_token`],
/// which is idempotent, so a rotation that arrives via both is
/// reloaded once in effect (the second reload swaps in the same
/// token). A file that disappears is skipped silently until it
/// reappears with a new mtime.
async fn watch_config_mtime(state: AppState) {
    let path = state.config.config_path();
    let mut last = fs_mtime(&path);
    let mut tick = tokio::time::interval(Duration::from_secs(CONFIG_WATCH_INTERVAL_SECS));
    loop {
        tick.tick().await;
        let current = fs_mtime(&path);
        match current {
            Some(t) if Some(t) != last => {
                last = Some(t);
                reload_token(&state, "config watch");
            }
            _ => last = current,
        }
    }
}

/// Background task: on every SIGHUP, reload the token from the config
/// file. Registering the signal stream also stops SIGHUP from killing
/// the process (its default disposition) — without this listener a
/// `pcms rotate-token` SIGHUP would terminate the server instead of
/// reloading it.
#[cfg(unix)]
async fn reload_token_on_sighup(state: AppState) {
    use tokio::signal::unix::{signal, SignalKind};
    let mut hup = match signal(SignalKind::hangup()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("cannot listen for SIGHUP ({e}); token reload disabled");
            return;
        }
    };
    loop {
        if hup.recv().await.is_none() {
            return;
        }
        reload_token(&state, "SIGHUP");
    }
}
