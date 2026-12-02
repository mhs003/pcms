//! Error sanitisation / redaction (spec §4).
//!
//! The redaction list is built once at startup and consists of three
//! substitutions, applied in this order:
//! 1. home directory path → `~`
//! 2. server directory path (the state dir) → `<server-dir>`
//! 3. bearer token (only if non-empty) → `<token>`
//!
//! Substitution is plain case-sensitive substring replacement, then the
//! result is truncated to 500 characters (after replacement). The order is
//! reproduced exactly, not "improved": a home path that is a prefix of the
//! server dir is replaced first, so the server-dir replacement may never match
//! inside such paths.
//!
//! The token substitution is LIVE: the redactor holds the process's current
//! bearer token (in a `std::sync::RwLock`, swapped by [`Redactor::set_token`]
//! on SIGHUP after `pcms rotate-token`), and the auth middleware reads it
//! back via [`Redactor::token`]. That is deliberate — the redactor must hold
//! the token to redact it, so it is the single live token store, and
//! `Config.token` is only the startup value. After a swap the new token is
//! authorised; the old token no longer authorises anything but stays on a
//! bounded retired list (the last [`MAX_RETIRED_TOKENS`]) so it is still
//! redacted from errors and log lines that mention it. The home/server-dir
//! substitutions are fixed at startup.

/// Maximum length of a sanitised error string, in characters.
pub const MAX_LEN: usize = 500;

/// How many retired (rotated-away) tokens stay redacted.
pub const MAX_RETIRED_TOKENS: usize = 4;

#[derive(Debug)]
pub struct Redactor {
    replacements: Vec<(String, String)>,
    /// The live bearer token. `RwLock` (not `Arc`/`arc-swap`): the
    /// redactor is already shared behind an `Arc` in `AppState`, so a
    /// plain lock is the whole swap mechanism — no new dependency.
    token: std::sync::RwLock<String>,
    /// Retired tokens, most recent first, capped at
    /// [`MAX_RETIRED_TOKENS`]: no longer authorised, still redacted.
    retired: std::sync::RwLock<Vec<String>>,
}

impl Clone for Redactor {
    /// Cloning snapshots the current token: the clone redacts (and, if
    /// used as a token store, authorises) with the token as of the
    /// clone. The server holds exactly one `Redactor` behind an `Arc`,
    /// so clones never diverge at runtime.
    fn clone(&self) -> Self {
        Self {
            replacements: self.replacements.clone(),
            token: std::sync::RwLock::new(self.token()),
            retired: std::sync::RwLock::new(
                self.retired
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
        }
    }
}

impl Redactor {
    pub fn new(home_dir: &str, server_dir: &str, token: &str) -> Self {
        let replacements = vec![
            (home_dir.to_string(), "~".to_string()),
            (server_dir.to_string(), "<server-dir>".to_string()),
        ];
        Self {
            replacements,
            token: std::sync::RwLock::new(token.to_string()),
            retired: std::sync::RwLock::new(Vec::new()),
        }
    }

    /// The current bearer token (empty if none was set). This is the
    /// live token the auth middleware authorises against.
    pub fn token(&self) -> String {
        self.token.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Atomically swap the live token (SIGHUP reload after
    /// `pcms rotate-token`). From now on the new token is authorised
    /// and redacted; the old token stops authorising but moves to the
    /// retired list so it stays redacted.
    pub fn set_token(&self, token: &str) {
        let old = {
            let mut cur = self.token.write().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *cur, token.to_string())
        };
        if !old.is_empty() && old != token {
            let mut retired = self.retired.write().unwrap_or_else(|e| e.into_inner());
            retired.retain(|t| t != &old);
            retired.insert(0, old);
            retired.truncate(MAX_RETIRED_TOKENS);
        }
    }

    /// Sanitise a free-form string: apply replacements in order, then cap
    /// at 500 characters.
    pub fn sanitize(&self, msg: &str) -> String {
        let mut out = msg.to_string();
        for (src, dst) in &self.replacements {
            if !src.is_empty() {
                out = out.replace(src.as_str(), dst.as_str());
            }
        }
        // The token replacement is last (as before) but reads the LIVE
        // token plus the retired list, longest first so a token that
        // contains another cannot leave a fragment behind.
        let mut tokens = vec![self.token()];
        tokens.extend(
            self.retired
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .cloned(),
        );
        tokens.sort_by_key(|t| std::cmp::Reverse(t.len()));
        for token in tokens {
            if !token.is_empty() {
                out = out.replace(token.as_str(), "<token>");
            }
        }
        if out.chars().count() > MAX_LEN {
            out = out.chars().take(MAX_LEN).collect();
        }
        out
    }

    /// Format an error as Python `_safe_error` does: `ClassName: message`,
    /// then sanitised (500-char cap applies to the whole string).
    pub fn safe_error(&self, class_name: &str, message: &str) -> String {
        self.sanitize(&format!("{class_name}: {message}"))
    }

    /// Sanitise a string for a single log line: escape CR/LF/tab and
    /// every other control character (so caller-supplied text cannot
    /// forge extra log lines), then apply the usual redaction.
    pub fn sanitize_log(&self, msg: &str) -> String {
        let mut escaped = String::with_capacity(msg.len());
        for c in msg.chars() {
            match c {
                '\r' => escaped.push_str("\\r"),
                '\n' => escaped.push_str("\\n"),
                '\t' => escaped.push_str("\\t"),
                c if c.is_control() => {
                    escaped.push_str(&format!("\\u{{{:x}}}", c as u32));
                }
                c => escaped.push(c),
            }
        }
        self.sanitize(&escaped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor() -> Redactor {
        Redactor::new(
            "/home/bruce",
            "/home/bruce/.local/state/pcms",
            "sekrit-token-123",
        )
    }

    #[test]
    fn home_replaced_before_server_dir() {
        // Home is a prefix of the server dir, so home wins (order preserved).
        let r = redactor();
        assert_eq!(
            r.sanitize("oops /home/bruce/.local/state/pcms/server.log"),
            "oops ~/.local/state/pcms/server.log"
        );
    }

    #[test]
    fn token_and_server_dir_replaced() {
        let r = redactor();
        assert_eq!(
            r.sanitize("token sekrit-token-123 leaked"),
            "token <token> leaked"
        );
    }

    #[test]
    fn cap_is_500_chars_after_replacement() {
        let r = redactor();
        let long = "x".repeat(600);
        assert_eq!(r.sanitize(&long).chars().count(), 500);
        // Cap counts characters, not bytes: multibyte chars are whole.
        let wide = "é".repeat(600);
        assert_eq!(r.sanitize(&wide).chars().count(), 500);
    }

    #[test]
    fn safe_error_prefixes_class_name() {
        let r = redactor();
        assert_eq!(
            r.safe_error("ValueError", "(1, 2) is outside the 3x4 screenshot"),
            "ValueError: (1, 2) is outside the 3x4 screenshot"
        );
    }

    #[test]
    fn empty_token_not_redacted() {
        let r = Redactor::new("/home/bruce", "/srv", "");
        assert_eq!(r.sanitize("nothing to hide"), "nothing to hide");
    }

    #[test]
    fn set_token_swaps_redaction_and_live_token() {
        let r = redactor();
        assert_eq!(r.token(), "sekrit-token-123");
        r.set_token("new-token-456");
        assert_eq!(r.token(), "new-token-456");
        assert_eq!(
            r.sanitize("token new-token-456 leaked"),
            "token <token> leaked"
        );
        // The old token no longer authorises, but stays redacted.
        assert_eq!(r.sanitize("old sekrit-token-123 here"), "old <token> here");
    }

    #[test]
    fn set_token_empty_retires_old_token() {
        let r = redactor();
        r.set_token("");
        assert_eq!(r.token(), "");
        // Empty current token redacts nothing itself, but the retired
        // token is still redacted.
        assert_eq!(r.sanitize("sekrit-token-123"), "<token>");
        assert_eq!(r.sanitize("nothing to hide"), "nothing to hide");
    }

    #[test]
    fn retired_tokens_capped_at_four() {
        let r = Redactor::new("/home/test", "/srv", "token-0-aaaa");
        for i in 1..=6 {
            r.set_token(&format!("token-{i}-aaaa"));
        }
        // Current + last four retired are redacted; older ones are not.
        assert_eq!(r.sanitize("token-6-aaaa"), "<token>");
        assert_eq!(r.sanitize("token-2-aaaa"), "<token>");
        assert_eq!(r.sanitize("token-1-aaaa"), "token-1-aaaa");
        assert_eq!(r.sanitize("token-0-aaaa"), "token-0-aaaa");
        // A clone carries the retired list.
        let c = r.clone();
        assert_eq!(c.sanitize("token-5-aaaa"), "<token>");
    }

    #[test]
    fn sanitize_log_escapes_controls_and_redacts() {
        let r = redactor();
        let out = r.sanitize_log("echo hi\nFAKE LOG LINE\r\n\tsekrit-token-123\u{7}");
        assert!(!out.contains('\n') && !out.contains('\r') && !out.contains('\t'));
        assert_eq!(out, "echo hi\\nFAKE LOG LINE\\r\\n\\t<token>\\u{7}");
    }

    #[test]
    fn clone_snapshots_token_at_clone_time() {
        let r = redactor();
        let c = r.clone();
        r.set_token("rotated-token");
        assert_eq!(c.token(), "sekrit-token-123");
        assert_eq!(r.token(), "rotated-token");
    }
}
