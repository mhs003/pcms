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
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::Value;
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
}

impl AppState {
    pub fn new(config: Arc<Config>, redactor: Arc<Redactor>) -> Self {
        let registry = ProcessRegistry::load(&config.state_dir);
        Self {
            config,
            redactor,
            ui_lock: Arc::new(tokio::sync::Mutex::new(())),
            registry: Arc::new(tokio::sync::Mutex::new(registry)),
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
    // The LIVE token, not the startup snapshot in `state.config.token`:
    // `pcms rotate-token` swaps it here via SIGHUP, so the next request
    // after a rotation is authorised against the new token.
    let token = state.redactor.token();
    match auth::authorize(&path, req.headers(), &token, &state.config.allowed_hosts) {
        Ok(()) => next.run(req).await,
        Err(f) => (f.status(), Json(f.body())).into_response(),
    }
}

pub fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/mcp", post(mcp_handler))
        .with_state(state.clone())
        // Axum's 2 MB default body limit would reject legitimate tool
        // payloads (write_file accepts up to 50 MB) with 413 before the
        // handler ever sees them; the per-tool caps enforce the limits
        // instead (wave-2 fix — the Python server has no body limit).
        .layer(DefaultBodyLimit::disable())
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
/// `io::Error`s with backoff. Returns on clean shutdown.
pub async fn run(state: AppState) {
    let host = state.config.host.clone();
    let port = state.config.port;
    tracing::info!("{SERVER_NAME} v{VERSION} starting on {host}:{port}");
    // Portable reload: the config-file watcher (2 s mtime poll) is
    // what makes rotation work on Windows, where SIGHUP does not
    // exist; on Unix the SIGHUP listener below is the fast path and
    // this is the backstop. (Detached: dropping a JoinHandle does not
    // stop the task.)
    std::mem::drop(tokio::spawn(watch_config_mtime(state.clone())));
    // SIGHUP reload: `pcms rotate-token` rewrites conf.toml, then
    // signals this process; the task swaps the live token without
    // touching the listener or the registry.
    #[cfg(unix)]
    std::mem::drop(tokio::spawn(reload_token_on_sighup(state.clone())));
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
        let serve = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal());
        match serve.await {
            Ok(()) => {
                // Clean shutdown (SIGTERM/SIGINT): exit 0, no rebind.
                tracing::info!("{SERVER_NAME} shutting down cleanly");
                return;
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
        Ok(cfg) if !cfg.token.is_empty() => {
            state.redactor.set_token(&cfg.token);
            tracing::info!("token reloaded ({source}); new token in effect");
        }
        Ok(_) => {
            tracing::error!(
                "{source} reload ignored: token is empty in the config file; keeping the current token"
            );
        }
        Err(e) => {
            let msg = state.redactor.sanitize(&e);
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
