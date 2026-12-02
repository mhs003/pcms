//! Bearer-token auth + Host-header allowlist (spec §3).
//!
//! Every request except the exact path `/health` must carry
//! `Authorization: Bearer <token>`, compared in constant time
//! (`subtle::ConstantTimeEq` on the UTF-8 bytes after the literal `Bearer `
//! prefix; the prefix is case-sensitive). Missing/malformed/wrong →
//! 401 JSON `{"error": "Unauthorized"}`.
//!
//! Host allowlist: `allowed_hosts` in conf.toml empty → protection OFF
//! (any Host accepted — the default, and the correct default for tailnet/LAN
//! use). Non-empty → a Host not on the list is rejected.
//!
//! DECISIONS (spec §13 items 1, 17 — not pinned by the Python code):
//! * Host rejection status is 400 with `{"error": "Invalid Host header"}`.
//! * Ordering: auth is checked FIRST, so a request failing both auth and
//!   host validation sees 401. (The Python middleware/SDK ordering is
//!   unpinned; auth-first keeps the token as the single gate for unauthenticated
//!   callers and matches the middleware-wraps-everything structure.)
//! * Host matching: both the header and each allowlist entry are parsed
//!   strictly ([`parse_host`]): whitespace/control/`@`/`/` are rejected,
//!   IPv6 must be bracketed, a port (single colon) must be 1-65535, and
//!   the host is lowercased with one trailing dot stripped. An entry
//!   without a port matches any port; an entry with a port matches only
//!   that port.

use axum::http::{HeaderMap, StatusCode};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// Window over which failed-auth attempts are counted per client IP.
pub const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(60);

/// Per-IP failed-authentication limiter: once an IP has `limit`
/// failures inside the window, further attempts are refused (429)
/// without checking the token, until the oldest failures age out. A
/// successful auth clears the IP's bucket. Time is injected (`now`)
/// so the logic is unit-testable without sleeping.
///
/// Tradeoff: clients behind a tunnel/proxy that presents a single
/// shared source IP share one bucket, so one client's failures can
/// rate-limit the others until the window passes.
pub struct FailedAuthLimiter {
    limit: usize,
    window: Duration,
    failures: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl FailedAuthLimiter {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            // A limit of 0 would lock everyone out; clamp to 1.
            limit: limit.max(1),
            window,
            failures: Mutex::new(HashMap::new()),
        }
    }

    fn prune_queue(queue: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        while let Some(&front) = queue.front() {
            match now.checked_duration_since(front) {
                Some(age) if age >= window => {
                    queue.pop_front();
                }
                _ => break,
            }
        }
    }

    /// Drop every expired entry; bounds memory when many distinct IPs
    /// have failed inside one window.
    fn prune_all(map: &mut HashMap<IpAddr, VecDeque<Instant>>, now: Instant, window: Duration) {
        map.retain(|_, queue| {
            Self::prune_queue(queue, now, window);
            !queue.is_empty()
        });
    }

    /// True iff `ip` already has `limit` failures inside the window
    /// and must be refused without an auth check.
    pub fn check(&self, ip: IpAddr, now: Instant) -> bool {
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 4096 {
            Self::prune_all(&mut map, now, self.window);
        }
        match map.get_mut(&ip) {
            Some(queue) => {
                Self::prune_queue(queue, now, self.window);
                let blocked = queue.len() >= self.limit;
                if queue.is_empty() {
                    map.remove(&ip);
                }
                blocked
            }
            None => false,
        }
    }

    pub fn record_failure(&self, ip: IpAddr, now: Instant) {
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 4096 {
            Self::prune_all(&mut map, now, self.window);
        }
        let queue = map.entry(ip).or_default();
        Self::prune_queue(queue, now, self.window);
        queue.push_back(now);
    }

    pub fn record_success(&self, ip: IpAddr) {
        let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(&ip);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthFailure {
    Unauthorized,
    InvalidHost,
}

impl AuthFailure {
    pub fn status(&self) -> StatusCode {
        match self {
            AuthFailure::Unauthorized => StatusCode::UNAUTHORIZED,
            AuthFailure::InvalidHost => StatusCode::BAD_REQUEST,
        }
    }

    pub fn body(&self) -> serde_json::Value {
        match self {
            AuthFailure::Unauthorized => serde_json::json!({"error": "Unauthorized"}),
            AuthFailure::InvalidHost => serde_json::json!({"error": "Invalid Host header"}),
        }
    }
}

/// Pure auth decision, unit-testable: `path` is the request path,
/// `headers` the request headers, `token` the configured token,
/// `allowed_hosts` the allowlist (empty = protection off).
pub fn authorize(
    path: &str,
    headers: &HeaderMap,
    token: &str,
    allowed_hosts: &[String],
) -> Result<(), AuthFailure> {
    if path == "/health" {
        return Ok(());
    }
    // A configured token below the minimum length never authorises
    // anything — in particular an empty configured token must not
    // match an empty presented one.
    if !crate::config::token_acceptable(token) {
        return Err(AuthFailure::Unauthorized);
    }
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(presented) = auth.strip_prefix("Bearer ") else {
        return Err(AuthFailure::Unauthorized);
    };
    // Constant-time compare; lengths must match first (subtle requires
    // equal-length slices).
    let same =
        presented.len() == token.len() && presented.as_bytes().ct_eq(token.as_bytes()).into();
    if !same {
        return Err(AuthFailure::Unauthorized);
    }
    if !allowed_hosts.is_empty() {
        let host = headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !host_allowed(host, allowed_hosts) {
            return Err(AuthFailure::InvalidHost);
        }
    }
    Ok(())
}

/// A strictly parsed Host header / allowlist entry: normalised host
/// (lowercase, one trailing dot stripped, IPv6 bracketed) plus an
/// optional port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHost {
    pub host: String,
    pub port: Option<u16>,
}

impl ParsedHost {
    /// Canonical string form (`host`, `host:port`, `[::1]:8765`).
    pub fn canonical(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }
}

fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u32 = text.parse().ok()?;
    if (1..=65535).contains(&port) {
        Some(port as u16)
    } else {
        None
    }
}

/// Strictly parse a Host header value or an `allowed_hosts` entry.
/// Rejects whitespace, control characters, `@` and `/` anywhere;
/// bracketed IPv6 with an optional port; otherwise at most one colon
/// introducing a numeric port in 1-65535. The hostname is lowercased
/// and one trailing dot is stripped (`host.` == `host`).
pub fn parse_host(value: &str) -> Option<ParsedHost> {
    if value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '@' || c == '/')
    {
        return None;
    }
    if let Some(rest) = value.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        let ip: Ipv6Addr = inside.parse().ok()?;
        let port = match after {
            "" => None,
            _ => Some(parse_port(after.strip_prefix(':')?)?),
        };
        return Some(ParsedHost {
            host: format!("[{ip}]"),
            port,
        });
    }
    let (host, port) = match value.split_once(':') {
        Some((h, p)) => {
            if p.contains(':') {
                return None;
            }
            (h, Some(parse_port(p)?))
        }
        None => (value, None),
    };
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return None;
    }
    Some(ParsedHost { host, port })
}

fn host_allowed(host: &str, allowed_hosts: &[String]) -> bool {
    let Some(header) = parse_host(host) else {
        return false;
    };
    allowed_hosts
        .iter()
        .any(|allowed| match parse_host(allowed) {
            Some(entry) => {
                entry.host == header.host && (entry.port.is_none() || entry.port == header.port)
            }
            None => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::{AUTHORIZATION, HOST};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";
    const BEARER: &str = "Bearer 0123456789abcdef0123456789abcdef";

    fn headers(auth: Option<&str>, host: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(a) = auth {
            h.insert(AUTHORIZATION, a.parse().unwrap());
        }
        if let Some(host) = host {
            h.insert(HOST, host.parse().unwrap());
        }
        h
    }

    #[test]
    fn health_exempt_from_auth() {
        // Note: uri().path() never includes the query string, so "/health?x=1"
        // arrives here as "/health" and is exempt; the path is matched exactly.
        assert!(authorize("/health", &headers(None, None), TOKEN, &[]).is_ok());
    }

    #[test]
    fn health_with_trailing_slash_not_exempt() {
        assert_eq!(
            authorize("/health/", &headers(None, None), TOKEN, &[]),
            Err(AuthFailure::Unauthorized)
        );
    }

    #[test]
    fn missing_wrong_and_basic_all_401() {
        let h = headers(None, None);
        assert_eq!(
            authorize("/mcp", &h, TOKEN, &[]),
            Err(AuthFailure::Unauthorized)
        );
        let h = headers(Some("Bearer wrong"), None);
        assert_eq!(
            authorize("/mcp", &h, TOKEN, &[]),
            Err(AuthFailure::Unauthorized)
        );
        let h = headers(Some("Basic tok"), None);
        assert_eq!(
            authorize("/mcp", &h, TOKEN, &[]),
            Err(AuthFailure::Unauthorized)
        );
        // Lowercase scheme is rejected (prefix is case-sensitive).
        let h = headers(Some("bearer tok"), None);
        assert_eq!(
            authorize("/mcp", &h, TOKEN, &[]),
            Err(AuthFailure::Unauthorized)
        );
        // "Bearer" with no trailing space/token is rejected.
        let h = headers(Some("Bearer"), None);
        assert_eq!(
            authorize("/mcp", &h, TOKEN, &[]),
            Err(AuthFailure::Unauthorized)
        );
    }

    #[test]
    fn correct_token_accepted() {
        let h = headers(Some(BEARER), None);
        assert!(authorize("/mcp", &h, TOKEN, &[]).is_ok());
    }

    #[test]
    fn host_allowlist_off_by_default() {
        let h = headers(Some(BEARER), Some("remote-pc.example.ts.net:8765"));
        assert!(authorize("/mcp", &h, TOKEN, &[]).is_ok());
    }

    #[test]
    fn host_allowlist_on_rejects_unknown() {
        let allowed = vec!["my-host.example.ts.net".to_string()];
        let h = headers(Some(BEARER), Some("evil.example:8765"));
        assert_eq!(
            authorize("/mcp", &h, TOKEN, &allowed),
            Err(AuthFailure::InvalidHost)
        );
        let h = headers(Some(BEARER), Some("my-host.example.ts.net:8765"));
        assert!(authorize("/mcp", &h, TOKEN, &allowed).is_ok());
    }

    #[test]
    fn auth_checked_before_host() {
        let allowed = vec!["my-host.example.ts.net".to_string()];
        let h = headers(Some("Bearer wrong"), Some("evil.example:8765"));
        assert_eq!(
            authorize("/mcp", &h, TOKEN, &allowed),
            Err(AuthFailure::Unauthorized)
        );
    }

    #[test]
    fn short_configured_token_never_authorises() {
        // Even a presented token that matches the short configured one.
        let h = headers(Some("Bearer abc123"), None);
        assert_eq!(
            authorize("/mcp", &h, "abc123", &[]),
            Err(AuthFailure::Unauthorized)
        );
        // Empty configured vs empty presented must not match.
        let h = headers(Some("Bearer "), None);
        assert_eq!(
            authorize("/mcp", &h, "", &[]),
            Err(AuthFailure::Unauthorized)
        );
        // /health stays exempt regardless.
        assert!(authorize("/health", &headers(None, None), "", &[]).is_ok());
    }

    #[test]
    fn parse_host_table() {
        let ok = |v: &str| parse_host(v).map(|h| h.canonical());
        assert_eq!(ok("[::1]:8765").as_deref(), Some("[::1]:8765"));
        assert_eq!(ok("[::1]").as_deref(), Some("[::1]"));
        assert_eq!(ok("[0:0:0:0:0:0:0:1]:80").as_deref(), Some("[::1]:80"));
        assert_eq!(ok("host.").as_deref(), Some("host"));
        assert_eq!(
            ok("HOST.Example.:8765").as_deref(),
            Some("host.example:8765")
        );
        assert_eq!(ok("127.0.0.1:8765").as_deref(), Some("127.0.0.1:8765"));
        for bad in [
            "host:0",
            "host:99999",
            "host:65536",
            "a:b:c",
            "::1",
            "ho st",
            "host\t:80",
            "user@host",
            "host/path",
            "host:",
            ":8765",
            "host:abc",
            "host:-1",
            "[::1",
            "[::1]x",
            "[not-ipv6]:80",
            "",
            ".host",
            "host..",
            "ho|st",
        ] {
            assert_eq!(parse_host(bad), None, "{bad:?} must be rejected");
        }
    }

    #[test]
    fn host_allowlist_port_semantics() {
        // Bare entry matches any port; ported entry only that port.
        assert!(host_allowed("example.com:9999", &["example.com".into()]));
        assert!(host_allowed("EXAMPLE.com.", &["example.com".into()]));
        assert!(host_allowed("[::1]:8765", &["[::1]".into()]));
        assert!(host_allowed("[::1]:8765", &["[::1]:8765".into()]));
        assert!(!host_allowed("[::1]:9999", &["[::1]:8765".into()]));
        assert!(!host_allowed("example.com", &["example.com:8765".into()]));
        // Malformed header never matches, even a malformed entry.
        assert!(!host_allowed("a:b:c", &["a:b:c".into()]));
        assert!(!host_allowed("evil.com@x", &["evil.com@x".into()]));
    }

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([127, 0, 0, last])
    }

    #[test]
    fn limiter_blocks_after_limit_failures() {
        let limiter = FailedAuthLimiter::new(3, AUTH_FAILURE_WINDOW);
        let now = Instant::now();
        for _ in 0..3 {
            assert!(!limiter.check(ip(1), now));
            limiter.record_failure(ip(1), now);
        }
        assert!(limiter.check(ip(1), now));
    }

    #[test]
    fn limiter_window_expires() {
        let limiter = FailedAuthLimiter::new(2, AUTH_FAILURE_WINDOW);
        let now = Instant::now();
        limiter.record_failure(ip(1), now);
        limiter.record_failure(ip(1), now);
        assert!(limiter.check(ip(1), now));
        let later = now + AUTH_FAILURE_WINDOW + Duration::from_secs(1);
        assert!(!limiter.check(ip(1), later));
    }

    #[test]
    fn limiter_success_clears_bucket() {
        let limiter = FailedAuthLimiter::new(2, AUTH_FAILURE_WINDOW);
        let now = Instant::now();
        limiter.record_failure(ip(1), now);
        limiter.record_failure(ip(1), now);
        assert!(limiter.check(ip(1), now));
        limiter.record_success(ip(1));
        assert!(!limiter.check(ip(1), now));
    }

    #[test]
    fn limiter_is_per_ip() {
        let limiter = FailedAuthLimiter::new(1, AUTH_FAILURE_WINDOW);
        let now = Instant::now();
        limiter.record_failure(ip(1), now);
        assert!(limiter.check(ip(1), now));
        assert!(!limiter.check(ip(2), now));
    }
}
