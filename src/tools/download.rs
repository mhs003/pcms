//! `download_file` (spec §5.9), with an SSRF guard.
//!
//! The URL is validated **before** any parent directory is created:
//! scheme must be http/https, credentials in the URL are rejected, the
//! host must match `[safety.download] allowed_hosts` when that list is
//! non-empty, and every resolved address must be a public IP unless
//! `[safety.network] allow_private = true`. Redirects are followed
//! manually (at most 20), re-validating and re-resolving every hop, and
//! the connection is pinned to the validated addresses
//! (`resolve_to_addrs`) so a DNS answer cannot change between the check
//! and the connect (rebinding/TOCTOU).
//!
//! After validation, parent directories are created; the destination
//! file is opened (truncating) only after a successful status. The body
//! streams in 8 KiB chunks with a running byte count; the over-cap chunk
//! is never written and the partial file is **deleted** on the cap path
//! only — any other mid-download failure leaves the partial file on disk
//! (spec §5.9, §13 item 8). No `Authorization` header (or any credential)
//! is ever sent to the target. Client timeout 600 s per hop.
//!
//! Error-class note: httpx raises `HTTPStatusError` for error statuses
//! and `RequestError` subclasses for transport failures; reqwest reports
//! both as `reqwest::Error`, so this port constructs the same class names
//! around reqwest's messages. SSRF rejections are generic and never echo
//! resolved addresses.

use crate::config::SafetyConfig;
use crate::server::AppState;
use crate::tools::{arg_str, err_dict, io_error_string, ok_dict, ToolResult};
use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

const CHUNK: usize = 8192;
const MAX_REDIRECTS: usize = 20;

/// True iff `ip` is a globally routable public address. Hand-rolled
/// (std's `is_global` is unstable): rejects loopback, private,
/// link-local, CGNAT, documentation, benchmarking, multicast and
/// reserved ranges. IPv4-mapped IPv6 addresses are classified by the
/// embedded IPv4 address.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0                                    // 0.0.0.0/8 "this host"
        || a == 10                              // 10.0.0.0/8 private
        || a == 127                             // 127.0.0.0/8 loopback
        || (a == 169 && b == 254)               // 169.254.0.0/16 link-local
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12 private
        || (a == 192 && b == 168)               // 192.168.0.0/16 private
        || (a == 100 && (64..=127).contains(&b)) // 100.64.0.0/10 CGNAT
        || (a == 192 && b == 0 && c == 0)       // 192.0.0.0/24 IETF special
        || (a == 192 && b == 0 && c == 2)       // 192.0.2.0/24 TEST-NET-1
        || (a == 198 && b == 51 && c == 100)    // 198.51.100.0/24 TEST-NET-2
        || (a == 203 && b == 0 && c == 113)     // 203.0.113.0/24 TEST-NET-3
        || (a == 198 && (b == 18 || b == 19))   // 198.18.0.0/15 benchmarking
        || (224..=239).contains(&a)             // 224.0.0.0/4 multicast
        || a >= 240) // 240.0.0.0/4 reserved (incl. broadcast)
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let seg = ip.segments();
    !(ip.is_loopback()                          // ::1
        || ip.is_unspecified()                  // ::
        || seg[0] & 0xffc0 == 0xfe80            // fe80::/10 link-local
        || seg[0] & 0xfe00 == 0xfc00            // fc00::/7 unique-local
        || seg[0] >> 8 == 0xff                  // ff00::/8 multicast
        || (seg[0] == 0x2001 && seg[1] == 0x0db8)) // 2001:db8::/32 documentation
}

/// Normalise a host for comparison: lowercase, no trailing dot, no
/// IPv6 brackets.
fn normalise_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// True iff `host` matches an entry of `allowed` exactly or as a
/// subdomain. An empty list allows any host.
fn host_allowed(host: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let host = normalise_host(host);
    allowed.iter().any(|entry| {
        let entry = normalise_host(entry);
        !entry.is_empty() && (host == entry || host.ends_with(&format!(".{entry}")))
    })
}

/// A URL that passed validation, with the addresses it resolved to.
struct Validated {
    url: reqwest::Url,
    /// Host string for DNS pinning; `None` for IP literals (nothing to pin).
    pin_host: Option<String>,
    addrs: Vec<SocketAddr>,
}

/// Validate one URL (initial or redirect target) and resolve its host.
/// Errors are generic: they never echo resolved addresses.
async fn validate_and_resolve(
    url: reqwest::Url,
    safety: &SafetyConfig,
) -> Result<Validated, String> {
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("download URL scheme must be http or https".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("download URL must not contain credentials".to_string());
    }
    let Some(host_str) = url.host_str() else {
        return Err("download URL has no host".to_string());
    };
    if !host_allowed(host_str, &safety.download.allowed_hosts) {
        return Err("download host is not in the allowed_hosts list".to_string());
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    // IP literals are classified directly; domains are resolved and
    // every answer is classified. (The URL parser normalises exotic
    // IPv4 spellings, so a literal always parses as an IpAddr here.)
    let host_norm = normalise_host(host_str);
    let (pin_host, addrs): (Option<String>, Vec<SocketAddr>) =
        if let Ok(ip) = host_norm.parse::<IpAddr>() {
            (None, vec![SocketAddr::new(ip, port)])
        } else {
            let resolved: Vec<SocketAddr> =
                match tokio::net::lookup_host((host_norm.as_str(), port)).await {
                    Ok(iter) => iter.collect(),
                    Err(_) => return Err("download host could not be resolved".to_string()),
                };
            if resolved.is_empty() {
                return Err("download host could not be resolved".to_string());
            }
            (Some(host_norm), resolved)
        };
    if !safety.network.allow_private && addrs.iter().any(|a| !is_public_ip(a.ip())) {
        return Err("download target resolves to a non-public address; set \
             [safety.network] allow_private = true to allow it"
            .to_string());
    }
    Ok(Validated {
        url,
        pin_host,
        addrs,
    })
}

pub async fn run(args: &Value, state: &AppState) -> ToolResult {
    let url = arg_str(args, "url", "").to_string();
    let destination = arg_str(args, "destination", "").to_string();
    let max = state.config.max_download_bytes;
    let safety = state.config.safety.clone();
    let redactor: Arc<crate::redact::Redactor> = state.redactor.clone();

    // 1. Validate + resolve BEFORE creating anything on disk.
    let parsed = match reqwest::Url::parse(&url) {
        Ok(u) => u,
        Err(_) => {
            return err_dict(
                redactor.safe_error("RequestError", "download URL is not a valid URL"),
            );
        }
    };
    let mut validated = match validate_and_resolve(parsed, &safety).await {
        Ok(v) => v,
        Err(msg) => return err_dict(redactor.safe_error("RequestError", &msg)),
    };

    let dest = PathBuf::from(&destination);
    // Self-protection: never overwrite pcms config/state/binary.
    if let Err(msg) = crate::safety::assert_not_protected(state, &dest) {
        return err_dict(redactor.sanitize(&msg));
    }
    // 2. Parent directories, after validation, before the request.
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return err_dict(io_error_string(
                    &redactor,
                    &e,
                    Some(&parent.to_string_lossy()),
                ));
            }
        }
    }
    // 3. GET, following redirects manually: every hop is re-validated,
    // re-resolved and pinned to the validated addresses.
    let mut redirects = 0usize;
    let resp = loop {
        let mut builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .redirect(reqwest::redirect::Policy::none());
        if let Some(host) = &validated.pin_host {
            builder = builder.resolve_to_addrs(host, &validated.addrs);
        }
        let client = match builder.build() {
            Ok(c) => c,
            Err(e) => {
                return err_dict(redactor.safe_error("RequestError", &e.to_string()));
            }
        };
        let resp = match client.get(validated.url.clone()).send().await {
            Ok(r) => r,
            Err(e) => {
                return err_dict(redactor.safe_error("RequestError", &e.to_string()));
            }
        };
        let status = resp.status();
        let is_redirect = matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308);
        if is_redirect {
            if let Some(location) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
            {
                if redirects >= MAX_REDIRECTS {
                    return err_dict(
                        redactor.safe_error("RequestError", "download exceeded the redirect limit"),
                    );
                }
                redirects += 1;
                let next = match validated.url.join(&location) {
                    Ok(u) => u,
                    Err(_) => {
                        return err_dict(redactor.safe_error(
                            "RequestError",
                            "download redirect target is not a valid URL",
                        ));
                    }
                };
                validated = match validate_and_resolve(next, &safety).await {
                    Ok(v) => v,
                    Err(msg) => return err_dict(redactor.safe_error("RequestError", &msg)),
                };
                continue;
            }
        }
        break resp;
    };
    // 4. HTTP error status → fail; the destination file is NOT created.
    let status = resp.status();
    if status.is_client_error() || status.is_server_error() {
        let kind = if status.is_client_error() {
            "Client error"
        } else {
            "Server error"
        };
        return err_dict(redactor.safe_error(
            "HTTPStatusError",
            &format!("{kind} '{status}' for url '{}'", validated.url),
        ));
    }
    // 5. Stream in 8 KiB chunks, appending to the destination (opened
    // "wb" — truncating any existing file at this point).
    let mut file = match tokio::fs::File::create(&dest).await {
        Ok(f) => f,
        Err(e) => return err_dict(io_error_string(&redactor, &e, Some(&destination))),
    };
    let mut downloaded: u64 = 0;
    let mut resp = resp;
    use tokio::io::AsyncWriteExt;
    while let Some(item) = resp.chunk().await.transpose() {
        let bytes = match item {
            Ok(b) => b,
            Err(e) => {
                // Non-cap failure: the partial file is left on disk.
                return err_dict(redactor.safe_error("RequestError", &e.to_string()));
            }
        };
        for piece in bytes.chunks(CHUNK) {
            downloaded += piece.len() as u64;
            if downloaded > max {
                // Over-cap chunk is never written; close and DELETE the
                // partial file.
                drop(file);
                let _ = tokio::fs::remove_file(&dest).await;
                return err_dict(format!("Download exceeded {max} bytes; aborted"));
            }
            if let Err(e) = file.write_all(piece).await {
                return err_dict(io_error_string(&redactor, &e, Some(&destination)));
            }
        }
    }
    if let Err(e) = file.flush().await {
        return err_dict(io_error_string(&redactor, &e, Some(&destination)));
    }
    drop(file);
    let size = tokio::fs::metadata(&dest)
        .await
        .map(|m| m.len())
        .unwrap_or(downloaded);
    let resolved = tokio::fs::canonicalize(&dest)
        .await
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| destination.clone());
    ok_dict(serde_json::json!({
        "success": true,
        "path": resolved,
        "size": size,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn public_ips_are_public() {
        for s in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "172.32.0.1",
            "100.128.0.1",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
        ] {
            assert!(is_public_ip(ip(s)), "{s} should be public");
        }
    }

    #[test]
    fn non_public_ips_are_blocked() {
        for s in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "127.0.0.1",
            "127.1.2.3",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
            "198.19.255.255",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "febf::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            assert!(!is_public_ip(ip(s)), "{s} should be blocked");
        }
    }

    #[test]
    fn host_allowlist_exact_and_subdomain() {
        assert!(host_allowed("anything.example", &[]));
        let allowed = vec!["example.com".to_string(), "127.0.0.1".to_string()];
        assert!(host_allowed("example.com", &allowed));
        assert!(host_allowed("cdn.example.com", &allowed));
        assert!(host_allowed("EXAMPLE.com.", &allowed));
        assert!(host_allowed("127.0.0.1", &allowed));
        assert!(!host_allowed("notexample.com", &allowed));
        assert!(!host_allowed("example.com.evil.com", &allowed));
        assert!(!host_allowed("other.com", &allowed));
    }

    #[tokio::test]
    async fn scheme_and_credentials_rejected() {
        let safety = SafetyConfig::default();
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/file",
            "gopher://example.com/",
            "http://user:pass@8.8.8.8/file",
            "https://user@8.8.8.8/file",
        ] {
            let parsed = reqwest::Url::parse(url).unwrap();
            assert!(
                validate_and_resolve(parsed, &safety).await.is_err(),
                "{url} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn private_literal_blocked_unless_allowed() {
        let url = reqwest::Url::parse("http://127.0.0.1:8765/health").unwrap();
        assert!(validate_and_resolve(url.clone(), &SafetyConfig::default())
            .await
            .is_err());
        let mut safety = SafetyConfig::default();
        safety.network.allow_private = true;
        assert!(validate_and_resolve(url, &safety).await.is_ok());
        // allow_private skips IP classification only: scheme still checked.
        let bad = reqwest::Url::parse("file:///etc/passwd").unwrap();
        assert!(validate_and_resolve(bad, &safety).await.is_err());
    }
}
