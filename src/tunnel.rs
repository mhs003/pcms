//! Optional public tunnel (OpenTunnel), embedded via the
//! `opentunnel` client crate.
//!
//! When `[tunnel] enabled = true`, `serve` connects one root route
//! (`@`, the tunnel hostname itself) to the local server port, so the
//! server is reachable at a stable public HTTPS hostname
//! (`https://<id>.opentunnel.xyz`, MCP at `.../mcp`). The tunnel
//! identity (hostname, certificate, private key, relay token) is
//! persisted by the crate under `<state dir>/opentunnel`, which is
//! what makes the address stable across restarts — and puts it on
//! the correct per-platform state path on Windows too, where the
//! crate's XDG defaults would be wrong.
//!
//! TLS terminates inside this process (blind TLS): the relay routes
//! by SNI and never sees plaintext or the private key. Public
//! exposure is opt-in, the bearer token is still required for every
//! MCP request, and a tunnel failure never takes the local server
//! down — the task logs and retries with backoff while the local
//! listener keeps serving.
//!
//! The relay API defaults to the hosted service; `[tunnel] api_url`
//! points at a self-hosted relay instead.

use crate::config::Config;
use crate::redact::Redactor;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Hosted relay API used when `[tunnel] api_url` is not set.
pub const DEFAULT_API_URL: &str = "https://opentunnel.xyz";

/// Tunnel profile name inside the identity storage. One pcms install
/// owns exactly one tunnel.
const PROFILE: &str = "pcms";

/// Root route name: the tunnel hostname itself (no subdomain label).
const ROOT_ROUTE: &str = "@";

/// How long `pcms tunnel enable` waits for first provisioning
/// (tunnel creation + certificate issuance) before giving up. The
/// identity may still complete later; re-running enable resumes it.
const PROVISION_TIMEOUT: Duration = Duration::from_secs(120);

/// Retry delays for the serving tunnel task after a failure; the
/// last value repeats. The crate itself reconnects the bridge with
/// its own backoff — this loop only covers provisioning/connect
/// failures that stop the tunnel outright.
const RETRY_BACKOFF: &[u64] = &[5, 15, 30, 60];

/// Tunnel state for CLI/GUI display. Never carries credentials: the
/// hostname is the public address, and `api_url` is validated to
/// contain no userinfo at config load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunnelInfo {
    pub enabled: bool,
    /// Effective relay API URL (configured or hosted default).
    pub api_url: String,
    /// True when `api_url` is the hosted default.
    pub api_is_default: bool,
    /// Provisioned public hostname, if an identity exists yet.
    pub hostname: Option<String>,
    pub public_url: Option<String>,
    pub mcp_url: Option<String>,
}

/// Directory holding the persisted tunnel identity.
pub fn storage_root(cfg: &Config) -> PathBuf {
    cfg.state_dir.join("opentunnel")
}

/// The relay API URL in effect (configured value, trimmed of a
/// trailing slash, or the hosted default).
pub fn effective_api_url(cfg: &Config) -> String {
    match &cfg.tunnel.api_url {
        Some(api_url) => api_url.trim().trim_end_matches('/').to_string(),
        None => DEFAULT_API_URL.to_string(),
    }
}

/// The provisioned tunnel hostname, read from the identity metadata
/// file only — the relay token and private key beside it are never
/// read for display purposes. `None` when no identity has been
/// provisioned yet (or the metadata is unreadable/invalid).
pub fn identity_hostname(cfg: &Config) -> Option<String> {
    let path = storage_root(cfg).join(PROFILE).join("tunnel.json");
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let hostname = value.get("hostname")?.as_str()?;
    // A bare hostname only (no port): anything else is not ours to
    // publish or allowlist.
    let parsed = crate::auth::parse_host(hostname)?;
    if parsed.port.is_some() {
        return None;
    }
    Some(parsed.host)
}

/// Current tunnel state for display (config + persisted identity).
pub fn info(cfg: &Config) -> TunnelInfo {
    let api_url = effective_api_url(cfg);
    let hostname = identity_hostname(cfg);
    TunnelInfo {
        enabled: cfg.tunnel.enabled,
        api_is_default: api_url == DEFAULT_API_URL,
        api_url,
        public_url: hostname.as_ref().map(|host| format!("https://{host}")),
        mcp_url: hostname.as_ref().map(|host| format!("https://{host}/mcp")),
        hostname,
    }
}

/// Host-header allowlist in effect for a request: the configured
/// list, plus the tunnel hostname when the tunnel is enabled and
/// provisioned — but only when a list is configured at all. An empty
/// configured list means protection is off, and enabling the tunnel
/// must not silently turn it on for local/LAN clients.
pub fn effective_allowed_hosts(
    configured: &[String],
    tunnel_hostname: Option<&str>,
) -> Vec<String> {
    let mut hosts = configured.to_vec();
    if let Some(hostname) = tunnel_hostname {
        if !hosts.is_empty() && !hosts.iter().any(|host| host == hostname) {
            hosts.push(hostname.to_string());
        }
    }
    hosts
}

fn client(cfg: &Config) -> Result<opentunnel::Client, String> {
    let api = url::Url::parse(&effective_api_url(cfg))
        .map_err(|e| format!("invalid tunnel api_url: {e}"))?;
    Ok(opentunnel::Client::new(opentunnel::ClientOptions {
        api: Some(api),
        storage: Some(opentunnel::Storage::at(storage_root(cfg))),
        ca_cert: None,
    }))
}

/// Provision the tunnel identity if needed (creating the tunnel and
/// waiting for its certificate, or resuming an interrupted
/// provision) and return the stable public hostname. Bounded by
/// [`PROVISION_TIMEOUT`]; on failure the config is untouched and
/// re-running resumes where this left off.
pub async fn ensure_identity(cfg: &Config) -> Result<String, String> {
    let client = client(cfg)?;
    match tokio::time::timeout(PROVISION_TIMEOUT, client.ensure(PROFILE)).await {
        Ok(Ok(identity)) => Ok(identity.hostname),
        Ok(Err(e)) => Err(format!("tunnel provisioning failed: {e}")),
        Err(_) => Err(format!(
            "tunnel provisioning timed out after {}s; check the network and run `pcms tunnel enable` again to resume",
            PROVISION_TIMEOUT.as_secs()
        )),
    }
}

/// Local target the root route forwards to: the configured bind
/// host, with all-interfaces binds mapped to loopback (you cannot
/// connect to `0.0.0.0` as a destination).
fn route_target(cfg: &Config) -> String {
    let host = match cfg.host.as_str() {
        "" | "0.0.0.0" | "::" | "[::]" => "127.0.0.1".to_string(),
        other if other.contains(':') && !other.starts_with('[') => format!("[{other}]"),
        other => other.to_string(),
    };
    format!("{host}:{}", cfg.port)
}

/// Spawn the serving tunnel task (no-op when the tunnel is
/// disabled). The task provisions/connects, publishes the hostname
/// into `hostname_slot` for the Host allowlist, logs the public
/// URLs, and retries failures with backoff forever; it never
/// returns an error to the server and never blocks the local
/// listener.
pub fn spawn(
    cfg: Arc<Config>,
    hostname_slot: Arc<RwLock<Option<String>>>,
    redactor: Arc<Redactor>,
) {
    if !cfg.tunnel.enabled {
        return;
    }
    std::mem::drop(tokio::spawn(async move {
        let mut attempt = 0usize;
        loop {
            match run_once(&cfg, &hostname_slot).await {
                Ok(()) => {
                    tracing::warn!("tunnel stopped; retrying");
                }
                Err(message) => {
                    let message = redactor.sanitize_log(&message);
                    tracing::error!("tunnel unavailable: {message}; local server keeps serving");
                }
            }
            let delay = RETRY_BACKOFF[attempt.min(RETRY_BACKOFF.len() - 1)];
            attempt += 1;
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
    }));
}

/// One provisioning + connect cycle. Returns when the tunnel stops
/// outright (fatal error); bridge disconnects/reconnects are handled
/// inside the crate and only logged here.
async fn run_once(cfg: &Config, hostname_slot: &Arc<RwLock<Option<String>>>) -> Result<(), String> {
    let hostname = ensure_identity(cfg).await?;
    if let Ok(mut slot) = hostname_slot.write() {
        *slot = Some(hostname.clone());
    }
    let client = client(cfg)?;
    let routes: opentunnel::Routes = [(
        ROOT_ROUTE.to_string(),
        opentunnel::Route::new(route_target(cfg)),
    )]
    .into();
    let mut tunnel = client
        .connect(PROFILE, routes)
        .map_err(|e| format!("tunnel connect failed: {e}"))?;
    tracing::info!(
        "tunnel enabled: public URL https://{hostname} (MCP https://{hostname}/mcp); bearer token still required"
    );

    // Log bridge state changes (not per-connection events: peer
    // addresses stay out of the log).
    let mut events = tunnel.subscribe();
    std::mem::drop(tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(opentunnel::Event::Connected { .. }) => {
                    tracing::info!("tunnel connected");
                }
                Ok(opentunnel::Event::Disconnected { reason }) => {
                    tracing::warn!("tunnel disconnected: {reason}");
                }
                Ok(opentunnel::Event::Reconnecting { attempt, delay_ms }) => {
                    tracing::warn!("tunnel reconnecting (attempt {attempt}, in {delay_ms} ms)");
                }
                Ok(opentunnel::Event::CertificateRenewed { expiry }) => {
                    tracing::info!("tunnel certificate renewed (expires {expiry})");
                }
                Ok(opentunnel::Event::Stopped { error }) => {
                    if let Some(error) = error {
                        tracing::error!("tunnel stopped: {error}");
                    }
                    break;
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }));

    match tunnel.ready().await {
        Ok(()) => tracing::info!("tunnel ready: https://{hostname}/mcp is reachable"),
        Err(e) => tracing::error!("tunnel failed to attach: {e}"),
    }
    tunnel
        .wait()
        .await
        .map_err(|e| format!("tunnel stopped: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TunnelConfig;
    use std::path::PathBuf;

    fn test_cfg(state_dir: PathBuf, tunnel: TunnelConfig) -> Config {
        Config {
            token: "0123456789abcdef0123456789abcdef".to_string(),
            host: "127.0.0.1".to_string(),
            port: 18765,
            allowed_hosts: vec![],
            max_shell_timeout: 600,
            max_read_bytes: 1024,
            max_write_bytes: 1024,
            max_download_bytes: 1024,
            max_shell_output_bytes: 1024,
            max_process_output_bytes: 1024,
            auth_failure_limit: 20,
            max_concurrent_requests: 32,
            screen_max_edge: 1568,
            screen_max_pixels: 1_150_000,
            max_list_entries: 10_000,
            max_list_depth: 32,
            safety: Default::default(),
            tunnel,
            config_dir: state_dir.join("config"),
            state_dir,
            home_dir: PathBuf::from("/home/test"),
        }
    }

    fn tmp_state(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pcms-tunnel-test-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn info_defaults_and_unprovisioned() {
        let state = tmp_state("info");
        let cfg = test_cfg(state.clone(), TunnelConfig::default());
        let info = info(&cfg);
        assert!(!info.enabled);
        assert_eq!(info.api_url, DEFAULT_API_URL);
        assert!(info.api_is_default);
        assert_eq!(info.hostname, None);
        assert_eq!(info.public_url, None);
        assert_eq!(info.mcp_url, None);
        assert_eq!(storage_root(&cfg), state.join("opentunnel"));
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn info_reads_provisioned_hostname_only() {
        let state = tmp_state("identity");
        let cfg = test_cfg(
            state.clone(),
            TunnelConfig {
                enabled: true,
                api_url: Some("https://relay.example.com/".to_string()),
            },
        );
        let dir = storage_root(&cfg).join(PROFILE);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("tunnel.json"),
            "{\"id\":\"abc\",\"hostname\":\"abc.opentunnel.xyz\",\"certificateExpiry\":\"2099-01-01T00:00:00.000Z\"}",
        )
        .unwrap();
        let info = info(&cfg);
        assert!(info.enabled);
        assert_eq!(info.api_url, "https://relay.example.com");
        assert!(!info.api_is_default);
        assert_eq!(info.hostname.as_deref(), Some("abc.opentunnel.xyz"));
        assert_eq!(
            info.public_url.as_deref(),
            Some("https://abc.opentunnel.xyz")
        );
        assert_eq!(
            info.mcp_url.as_deref(),
            Some("https://abc.opentunnel.xyz/mcp")
        );

        // A hostname with a port, or garbage metadata, is not
        // published or allowlisted.
        std::fs::write(
            dir.join("tunnel.json"),
            "{\"hostname\":\"abc.opentunnel.xyz:443\"}",
        )
        .unwrap();
        assert_eq!(identity_hostname(&cfg), None);
        std::fs::write(dir.join("tunnel.json"), "not json").unwrap();
        assert_eq!(identity_hostname(&cfg), None);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn allowed_hosts_gains_tunnel_hostname_only_when_list_configured() {
        // Empty configured list = protection off; tunnel must not
        // turn it on.
        assert!(effective_allowed_hosts(&[], Some("abc.opentunnel.xyz")).is_empty());
        let configured = vec!["lan.example".to_string()];
        assert_eq!(
            effective_allowed_hosts(&configured, Some("abc.opentunnel.xyz")),
            vec!["lan.example", "abc.opentunnel.xyz"]
        );
        // Already listed: no duplicate. No hostname: unchanged.
        assert_eq!(
            effective_allowed_hosts(&configured, Some("lan.example")),
            configured
        );
        assert_eq!(effective_allowed_hosts(&configured, None), configured);
    }

    #[test]
    fn route_target_maps_all_interfaces_to_loopback() {
        let state = tmp_state("target");
        let mut cfg = test_cfg(state.clone(), TunnelConfig::default());
        assert_eq!(route_target(&cfg), "127.0.0.1:18765");
        cfg.host = "0.0.0.0".to_string();
        assert_eq!(route_target(&cfg), "127.0.0.1:18765");
        cfg.host = "192.168.1.10".to_string();
        assert_eq!(route_target(&cfg), "192.168.1.10:18765");
        cfg.host = "::1".to_string();
        assert_eq!(route_target(&cfg), "[::1]:18765");
        let _ = std::fs::remove_dir_all(&state);
    }
}
