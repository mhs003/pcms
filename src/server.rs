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
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

/// Shared state: config, redactor, the UI serialisation lock, and the
/// process registry (guarded by an async mutex; all registry mutation
/// happens under it, matching Python's single `_procs_lock`).
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub redactor: Arc<Redactor>,
    pub ui_lock: Arc<tokio::sync::Mutex<()>>,
    pub registry: Arc<tokio::sync::Mutex<ProcessRegistry>>,
}

impl AppState {
    pub fn new(config: Arc<Config>, redactor: Arc<Redactor>) -> Self {
        let registry = ProcessRegistry::load(&config.state_dir());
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
    match auth::authorize(
        &path,
        req.headers(),
        &state.config.token,
        &state.config.allowed_hosts,
    ) {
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
