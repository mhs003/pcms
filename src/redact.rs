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

/// Maximum length of a sanitised error string, in characters.
pub const MAX_LEN: usize = 500;

#[derive(Debug, Clone)]
pub struct Redactor {
    replacements: Vec<(String, String)>,
}

impl Redactor {
    pub fn new(home_dir: &str, server_dir: &str, token: &str) -> Self {
        let mut replacements = vec![
            (home_dir.to_string(), "~".to_string()),
            (server_dir.to_string(), "<server-dir>".to_string()),
        ];
        if !token.is_empty() {
            replacements.push((token.to_string(), "<token>".to_string()));
        }
        Self { replacements }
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
}
