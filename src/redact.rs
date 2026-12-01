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
//! authorised and redacted, and the old token is neither: it is dead, so
//! there is nothing left to redact it from. The home/server-dir
//! substitutions are fixed at startup.

/// Maximum length of a sanitised error string, in characters.
pub const MAX_LEN: usize = 500;

#[derive(Debug)]
pub struct Redactor {
    replacements: Vec<(String, String)>,
    /// The live bearer token. `RwLock` (not `Arc`/`arc-swap`): the
    /// redactor is already shared behind an `Arc` in `AppState`, so a
    /// plain lock is the whole swap mechanism — no new dependency.
    token: std::sync::RwLock<String>,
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
        }
    }

    /// The current bearer token (empty if none was set). This is the
    /// live token the auth middleware authorises against.
    pub fn token(&self) -> String {
        self.token.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Atomically swap the live token (SIGHUP reload after
    /// `pcms rotate-token`). From now on the new token is authorised
    /// and redacted, and the old token is neither.
    pub fn set_token(&self, token: &str) {
        *self.token.write().unwrap_or_else(|e| e.into_inner()) = token.to_string();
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
        // token, so a rotated token is redacted and a dead one is not.
        let token = self.token();
        if !token.is_empty() {
            out = out.replace(token.as_str(), "<token>");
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
        // The old token is dead: it is no longer redacted.
        assert_eq!(
            r.sanitize("old sekrit-token-123 here"),
            "old sekrit-token-123 here"
        );
    }

    #[test]
    fn set_token_empty_stops_redaction() {
        let r = redactor();
        r.set_token("");
        assert_eq!(r.token(), "");
        assert_eq!(r.sanitize("sekrit-token-123"), "sekrit-token-123");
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
