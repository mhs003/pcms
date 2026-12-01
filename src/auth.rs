//! Bearer-token auth + Host-header allowlist (spec §3).
//!
//! Every request except the exact path `/health` must carry
//! `Authorization: Bearer <token>`, compared in constant time
//! (`subtle::ConstantTimeEq` on the UTF-8 bytes after the literal `Bearer `
//! prefix; the prefix is case-sensitive). Missing/malformed/wrong →
//! 401 JSON `{"error": "Unauthorized"}`.
//!
//! Host allowlist: `REMOTE_PC_MCP_ALLOWED_HOSTS` empty → protection OFF
//! (any Host accepted — the default, and the correct default for tailnet/LAN
//! use). Non-empty → a Host not on the list is rejected.
//!
//! DECISIONS (spec §13 items 1, 17 — not pinned by the Python code):
//! * Host rejection status is 400 with `{"error": "Invalid Host header"}`.
//! * Ordering: auth is checked FIRST, so a request failing both auth and
//!   host validation sees 401. (The Python middleware/SDK ordering is
//!   unpinned; auth-first keeps the token as the single gate for unauthenticated
//!   callers and matches the middleware-wraps-everything structure.)
//! * Host matching: the header's host part (port stripped) is compared to
//!   the allowlist, and the full `host:port` value is also accepted if it
//!   appears literally in the list. Host comparison is case-insensitive
//!   (DNS names are case-insensitive; the Python SDK compares case-insensitively).

use axum::http::{HeaderMap, StatusCode};
use subtle::ConstantTimeEq;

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

fn host_allowed(host: &str, allowed_hosts: &[String]) -> bool {
    // Strip a single trailing :port for the bare-host comparison.
    let bare = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host) || allowed.eq_ignore_ascii_case(bare))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::{AUTHORIZATION, HOST};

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
        assert!(authorize("/health", &headers(None, None), "tok", &[]).is_ok());
    }

    #[test]
    fn health_with_trailing_slash_not_exempt() {
        assert_eq!(
            authorize("/health/", &headers(None, None), "tok", &[]),
            Err(AuthFailure::Unauthorized)
        );
    }

    #[test]
    fn missing_wrong_and_basic_all_401() {
        let h = headers(None, None);
        assert_eq!(
            authorize("/mcp", &h, "tok", &[]),
            Err(AuthFailure::Unauthorized)
        );
        let h = headers(Some("Bearer wrong"), None);
        assert_eq!(
            authorize("/mcp", &h, "tok", &[]),
            Err(AuthFailure::Unauthorized)
        );
        let h = headers(Some("Basic tok"), None);
        assert_eq!(
            authorize("/mcp", &h, "tok", &[]),
            Err(AuthFailure::Unauthorized)
        );
        // Lowercase scheme is rejected (prefix is case-sensitive).
        let h = headers(Some("bearer tok"), None);
        assert_eq!(
            authorize("/mcp", &h, "tok", &[]),
            Err(AuthFailure::Unauthorized)
        );
        // "Bearer" with no trailing space/token is rejected.
        let h = headers(Some("Bearer"), None);
        assert_eq!(
            authorize("/mcp", &h, "tok", &[]),
            Err(AuthFailure::Unauthorized)
        );
    }

    #[test]
    fn correct_token_accepted() {
        let h = headers(Some("Bearer tok"), None);
        assert!(authorize("/mcp", &h, "tok", &[]).is_ok());
    }

    #[test]
    fn host_allowlist_off_by_default() {
        let h = headers(Some("Bearer tok"), Some("remote-pc.example.ts.net:8765"));
        assert!(authorize("/mcp", &h, "tok", &[]).is_ok());
    }

    #[test]
    fn host_allowlist_on_rejects_unknown() {
        let allowed = vec!["my-host.example.ts.net".to_string()];
        let h = headers(Some("Bearer tok"), Some("evil.example:8765"));
        assert_eq!(
            authorize("/mcp", &h, "tok", &allowed),
            Err(AuthFailure::InvalidHost)
        );
        let h = headers(Some("Bearer tok"), Some("my-host.example.ts.net:8765"));
        assert!(authorize("/mcp", &h, "tok", &allowed).is_ok());
    }

    #[test]
    fn auth_checked_before_host() {
        let allowed = vec!["my-host.example.ts.net".to_string()];
        let h = headers(Some("Bearer wrong"), Some("evil.example:8765"));
        assert_eq!(
            authorize("/mcp", &h, "tok", &allowed),
            Err(AuthFailure::Unauthorized)
        );
    }
}
