//! Property-based tests (proptest): invariants of the pure modules
//! (redaction, screen math, keyboard builders), config loading, token
//! rotation in the config file, and the path guard.
//!
//! Generators are deliberately constrained so the invariants are the
//! real contract, not accidents of the generator: e.g. redaction
//! filler cannot itself contain the token, screen desktops are
//! realistic positive sizes, and config values stay inside the
//! documented valid ranges except where the property is rejection.
//!
//! Everything file-touching happens in fresh temp scratch dirs.
//! Regression seeds: see TESTING.md (committed, never ignored).

use pcms::config::{default_conf_toml, load_from, rotate_token_in_file, PathsSafetyConfig};
use pcms::keys::{
    combo_events, named_vk, text_events, EXTENDED, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE,
};
use pcms::redact::{Redactor, MAX_LEN};
use pcms::safety::{check_path_dirs, PathAccess};
use pcms::screen::{
    check_point_possibly_inside, image_size, round_half_even, scale_for, to_desktop, Desktop,
};
use proptest::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn scratch(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("pcms-prop-{}-{n}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------------------------------------------------------------------
// Redaction
// ---------------------------------------------------------------------

proptest! {
    /// Secrets embedded anywhere in a message never survive
    /// sanitisation, and the output is always capped at 500 chars.
    /// Filler is `[a-z ]` so it cannot accidentally contain the
    /// token (`tok-…`, has a hyphen/digits) or the home path (`/…`).
    #[test]
    fn redaction_never_leaks_and_caps(
        filler in "[a-z ]{0,700}",
        token_suffix in "[a-z0-9]{24,40}",
        user in "[a-z]{3,10}",
        repeats in 1usize..6,
    ) {
        let token = format!("tok-{token_suffix}");
        let home = format!("/home/{user}");
        let server_dir = format!("{home}/.local/state/pcms");
        let r = Redactor::new(&home, &server_dir, &token);
        let mut msg = String::new();
        for _ in 0..repeats {
            msg.push_str(&filler);
            msg.push_str(&token);
            msg.push(' ');
            msg.push_str(&server_dir);
            msg.push(' ');
            msg.push_str(&home);
            msg.push(' ');
        }
        let out = r.sanitize(&msg);
        prop_assert!(!out.contains(&token), "token leaked: {out}");
        prop_assert!(!out.contains(&home), "home leaked: {out}");
        prop_assert!(out.chars().count() <= MAX_LEN);
        // Log sanitisation: same, plus no raw control characters.
        let logged = r.sanitize_log(&format!("{msg}\nforged\rline\t{token}"));
        prop_assert!(!logged.contains(&token));
        prop_assert!(!logged.contains('\n') && !logged.contains('\r') && !logged.contains('\t'));
        prop_assert!(logged.chars().count() <= MAX_LEN);
    }

    /// Sanitising an already-sanitised message (built from whole
    /// pieces joined by spaces, so replacements cannot join fragments
    /// into a new secret) changes nothing.
    #[test]
    fn redaction_idempotent_on_piecewise_messages(
        pieces in proptest::collection::vec(0usize..4, 0..24),
        word in "[a-z]{1,12}",
    ) {
        let token = "tok-0123456789abcdef0123456789abcdef";
        let home = "/home/proptest";
        let server_dir = "/srv/pcms-state";
        let r = Redactor::new(home, server_dir, token);
        let parts: Vec<&str> = pieces
            .iter()
            .map(|p| match p {
                0 => word.as_str(),
                1 => token,
                2 => home,
                _ => server_dir,
            })
            .collect();
        let msg = parts.join(" ");
        let once = r.sanitize(&msg);
        prop_assert_eq!(r.sanitize(&once), once);
    }
}

// ---------------------------------------------------------------------
// Screen math (realistic desktop ranges)
// ---------------------------------------------------------------------

fn desktop_strategy() -> impl Strategy<Value = Desktop> {
    (
        -10_000i64..=10_000,
        -10_000i64..=10_000,
        1i64..=20_000,
        1i64..=20_000,
    )
        .prop_map(|(left, top, width, height)| Desktop::new(left, top, width, height))
}

proptest! {
    #[test]
    fn scale_is_finite_and_never_enlarges(
        desktop in desktop_strategy(),
        max_edge in 0i64..=8_000,
        max_pixels in 0i64..=20_000_000,
    ) {
        let scale = scale_for(desktop, max_edge, max_pixels);
        prop_assert!(scale.is_finite() && scale > 0.0 && scale <= 1.0, "scale {scale}");
        let (w, h) = image_size(desktop, scale);
        prop_assert!(w >= 1 && h >= 1);
        if max_edge > 0 {
            prop_assert!(w.max(h) <= max_edge, "image {w}x{h} exceeds edge {max_edge}");
        }
        if max_pixels > 0 {
            // Each dimension rounds by at most 0.5 px, so the pixel
            // count may exceed the cap only by that rounding slack.
            let pixels = w as i128 * h as i128;
            let slack = (w as i128 + h as i128) / 2 + 1;
            prop_assert!(
                pixels <= max_pixels as i128 + slack,
                "image {w}x{h}={pixels} exceeds pixels {max_pixels} + slack {slack}"
            );
        }
        // No limits: desktop pixels, exactly.
        prop_assert_eq!(scale_for(desktop, 0, 0), 1.0);
        prop_assert_eq!(image_size(desktop, 1.0), (desktop.width, desktop.height));
    }

    #[test]
    fn to_desktop_inside_lands_in_desktop_outside_errors(
        desktop in desktop_strategy(),
        max_edge in 1i64..=8_000,
        max_pixels in 0i64..=20_000_000,
        fx in 0.0f64..1.0,
        fy in 0.0f64..1.0,
    ) {
        let scale = scale_for(desktop, max_edge, max_pixels);
        let (w, h) = image_size(desktop, scale);
        let x = ((w as f64) * fx) as i64;
        let y = ((h as f64) * fy) as i64;
        let (dx, dy) = to_desktop(x, y, desktop, scale).unwrap();
        prop_assert!(desktop.left <= dx && dx < desktop.left + desktop.width);
        prop_assert!(desktop.top <= dy && dy < desktop.top + desktop.height);
        // Just outside each edge: the exact documented error.
        for (ox, oy) in [(-1, y), (x, -1), (w, y), (x, h)] {
            prop_assert_eq!(
                to_desktop(ox, oy, desktop, scale),
                Err(format!("({ox}, {oy}) is outside the {w}x{h} screenshot"))
            );
        }
    }

    #[test]
    fn check_point_matches_its_contract(
        x in -100i64..=100_000,
        y in -100i64..=100_000,
        max_edge in -5i64..=10_000,
    ) {
        let expected_ok =
            x >= 0 && y >= 0 && (max_edge <= 0 || (x < max_edge && y < max_edge));
        prop_assert_eq!(check_point_possibly_inside(x, y, max_edge).is_ok(), expected_ok);
    }

    #[test]
    fn round_half_even_is_nearest_integer(
        x in -1_000_000.0f64..1_000_000.0,
    ) {
        let r = round_half_even(x);
        prop_assert_eq!(r.fract(), 0.0);
        prop_assert!((r - x).abs() <= 0.5, "round({x}) = {r}");
    }

    #[test]
    fn round_half_even_ties_go_to_even(n in -10_000i64..=10_000) {
        let r = round_half_even(n as f64 + 0.5);
        prop_assert_eq!(r.fract(), 0.0);
        prop_assert_eq!((r as i64) % 2, 0, "round({}.5) = {} not even", n, r);
    }
}

// ---------------------------------------------------------------------
// Keyboard builders
// ---------------------------------------------------------------------

const KEY_NAMES: &[&str] = &[
    "ctrl",
    "shift",
    "alt",
    "win",
    "enter",
    "tab",
    "esc",
    "space",
    "left",
    "right",
    "up",
    "down",
    "home",
    "end",
    "delete",
    "insert",
    "ctrlright",
    "altright",
    "shiftright",
    "capslock",
    "numlock",
    "a",
    "z",
    "0",
    "9",
    "f1",
    "f12",
    "f24",
    ";",
    "=",
    "/",
];

proptest! {
    /// A valid combo: every key down in order, then up in reverse,
    /// extended flag exactly for the EXTENDED set, keyup only in the
    /// second half.
    #[test]
    fn combo_events_order_and_flags(
        idxs in proptest::collection::vec(0usize..KEY_NAMES.len(), 1..6),
    ) {
        let names: Vec<&str> = idxs.iter().map(|i| KEY_NAMES[*i]).collect();
        let events = combo_events(&names.join("+")).unwrap();
        let vks: Vec<u16> = names.iter().map(|n| named_vk(n).unwrap()).collect();
        prop_assert_eq!(events.len(), 2 * vks.len());
        for (i, vk) in vks.iter().enumerate() {
            let down = events[i];
            prop_assert_eq!(down.vk, *vk);
            prop_assert_eq!(down.flags & KEYEVENTF_KEYUP, 0);
            prop_assert_eq!(
                down.flags & KEYEVENTF_EXTENDEDKEY != 0,
                EXTENDED.contains(vk)
            );
            let up = events[events.len() - 1 - i];
            prop_assert_eq!(up.vk, *vk);
            prop_assert!(up.flags & KEYEVENTF_KEYUP != 0);
            prop_assert_eq!(
                up.flags & KEYEVENTF_EXTENDEDKEY != 0,
                EXTENDED.contains(vk)
            );
        }
    }

    /// Arbitrary key strings: never panic; either a well-formed
    /// event list or a `ValueError:` message.
    #[test]
    fn combo_events_arbitrary_never_panics(key in ".{0,64}") {
        match combo_events(&key) {
            Ok(events) => prop_assert_eq!(events.len() % 2, 0),
            Err(e) => prop_assert!(e.starts_with("ValueError:"), "error: {e}"),
        }
    }

    /// Text events: down/up pairs; CR/LF/TAB are virtual keys, every
    /// other char is one Unicode pair per UTF-16 code unit (so an
    /// astral char is a surrogate pair = 4 events).
    #[test]
    fn text_events_utf16_pairs(
        chars in proptest::collection::vec(
            prop_oneof![
                Just('a'), Just('Z'), Just(' '), Just('é'), Just('😀'),
                Just('\n'), Just('\t'), Just('\r'), Just('+'),
            ],
            0..40,
        ),
    ) {
        let text: String = chars.into_iter().collect();
        let events = text_events(&text);
        let normalized = text.replace("\r\n", "\n");
        let expected: usize = normalized
            .chars()
            .map(|c| {
                if matches!(c, '\r' | '\n' | '\t') {
                    2
                } else {
                    2 * c.len_utf16()
                }
            })
            .sum();
        prop_assert_eq!(events.len(), expected);
        for pair in events.as_chunks::<2>().0 {
            prop_assert_eq!(pair[0].vk, pair[1].vk);
            prop_assert_eq!(pair[0].scan, pair[1].scan);
            prop_assert_eq!(pair[0].flags & KEYEVENTF_KEYUP, 0);
            prop_assert!(pair[1].flags & KEYEVENTF_KEYUP != 0);
            if pair[0].vk == 0 {
                prop_assert!(pair[0].flags & KEYEVENTF_UNICODE != 0);
            }
        }
    }
}

// ---------------------------------------------------------------------
// Config loading / token rotation
// ---------------------------------------------------------------------

fn write_and_load(dir: &Path, content: &str) -> Result<pcms::config::Config, String> {
    let path = dir.join("conf.toml");
    std::fs::write(&path, content).unwrap();
    load_from(&path, dir, &dir.join("state"), &dir.join("home"))
}

proptest! {
    /// Valid values round-trip through conf.toml exactly.
    #[test]
    fn config_round_trip(
        token in "[0-9a-f]{32,64}",
        port in 1u32..=65535,
        max_shell_timeout in 1u64..=86_400,
        screen_max_edge in 0i64..=65_536,
        auth_failure_limit in 1usize..=100_000,
        read_only in any::<bool>(),
    ) {
        let dir = scratch("roundtrip");
        let content = format!(
            "token = \"{token}\"\nhost = \"127.0.0.1\"\nport = {port}\n\
             max_shell_timeout = {max_shell_timeout}\n\
             screen_max_edge = {screen_max_edge}\n\
             auth_failure_limit = {auth_failure_limit}\n\
             [safety]\nread_only = {read_only}\n"
        );
        let cfg = write_and_load(&dir, &content).unwrap();
        prop_assert_eq!(cfg.token, token);
        prop_assert_eq!(cfg.port as u32, port);
        prop_assert_eq!(cfg.max_shell_timeout, max_shell_timeout);
        prop_assert_eq!(cfg.screen_max_edge, screen_max_edge);
        prop_assert_eq!(cfg.auth_failure_limit, auth_failure_limit);
        prop_assert_eq!(cfg.safety.read_only, read_only);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An unknown top-level key is always rejected.
    #[test]
    fn config_unknown_key_rejected(key in "[a-z_]{3,12}") {
        const KNOWN: &[&str] = &[
            "token", "host", "port", "allowed_hosts", "max_shell_timeout",
            "max_read_bytes", "max_write_bytes", "max_download_bytes",
            "max_shell_output_bytes", "max_process_output_bytes",
            "auth_failure_limit", "max_concurrent_requests",
            "screen_max_edge", "screen_max_pixels", "max_list_entries",
            "max_list_depth", "safety",
        ];
        prop_assume!(!KNOWN.contains(&key.as_str()));
        let dir = scratch("unknown");
        let content = format!("token = \"t\"\n{key} = 1\n");
        prop_assert!(write_and_load(&dir, &content).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ports above 65535 are always rejected (never wrapped).
    #[test]
    fn config_port_above_65535_rejected(port in 65_536u32..=1_000_000) {
        let dir = scratch("port");
        let content = format!("token = \"t\"\nport = {port}\n");
        let err = write_and_load(&dir, &content).unwrap_err();
        prop_assert!(err.contains("port"), "error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Rotation replaces only the token line: every other line is
    /// byte-identical, the new token loads, and (Unix) the file is
    /// mode 0600 afterwards.
    #[test]
    fn rotate_token_preserves_other_lines(
        old_token in "[0-9a-f]{32,48}",
        new_token in "[0-9a-f]{32,48}",
        port in 1u32..=65535,
        comment in "[a-z ]{0,40}",
        token_first in any::<bool>(),
    ) {
        prop_assume!(old_token != new_token);
        let dir = scratch("rotate");
        let path = dir.join("conf.toml");
        let token_line = format!("token = \"{old_token}\" # keep me");
        let other = [
            format!("# {comment}"),
            "host = \"127.0.0.1\"".to_string(),
            format!("port = {port}"),
            String::new(),
        ];
        let mut lines: Vec<String> = Vec::new();
        if token_first {
            lines.push(token_line.clone());
            lines.extend(other.iter().cloned());
        } else {
            lines.extend(other.iter().cloned());
            lines.push(token_line.clone());
        }
        let original = lines.join("\n") + "\n";
        std::fs::write(&path, &original).unwrap();
        rotate_token_in_file(&path, &new_token).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        let after_lines: Vec<&str> = after.lines().collect();
        prop_assert_eq!(after_lines.len(), lines.len());
        for (before, after_line) in lines.iter().zip(after_lines.iter()) {
            if before == &token_line {
                let expected = format!("token = \"{new_token}\" # keep me");
                prop_assert_eq!(*after_line, expected.as_str());
            } else {
                prop_assert_eq!(*after_line, before.as_str());
            }
        }
        let cfg = load_from(&path, &dir, &dir.join("state"), &dir.join("home")).unwrap();
        prop_assert_eq!(cfg.token, new_token);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            prop_assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A malformed config is an error and is left byte-identical.
    #[test]
    fn rotate_token_malformed_unchanged(
        garbage in "[a-z =\"\\[\\]]{0,60}",
        new_token in "[0-9a-f]{32,48}",
    ) {
        // Only cases that genuinely fail to parse as a config.
        let dir = scratch("rotate-bad");
        let path = dir.join("conf.toml");
        let content = format!("token = \"old\"\n[broken\n{garbage}\n");
        std::fs::write(&path, &content).unwrap();
        prop_assert!(rotate_token_in_file(&path, &new_token).is_err());
        prop_assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn default_conf_template_parses_to_defaults() {
    let dir = scratch("template");
    let token = "0123456789abcdef0123456789abcdef";
    let cfg = write_and_load(&dir, &default_conf_toml(token)).unwrap();
    assert_eq!(cfg.token, token);
    assert_eq!(cfg.port, 8765);
    assert_eq!(cfg.host, "127.0.0.1");
    assert!(!cfg.safety.read_only);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------
// Path guard (pure decision function with injected dirs)
// ---------------------------------------------------------------------

struct PathFixture {
    root: PathBuf,
    config: PathBuf,
    state: PathBuf,
    work: PathBuf,
}

fn path_fixture(tag: &str) -> PathFixture {
    let root = scratch(tag);
    let config = root.join("config");
    let state = root.join("state");
    let work = root.join("work");
    for d in [&config, &state, &work] {
        std::fs::create_dir_all(d).unwrap();
    }
    PathFixture {
        root,
        config,
        state,
        work,
    }
}

impl PathFixture {
    fn check(&self, paths: &PathsSafetyConfig, target: &Path, access: PathAccess) -> bool {
        check_path_dirs(
            paths,
            &self.config,
            &self.state,
            &self.root,
            None,
            &self.root,
            target,
            access,
        )
        .is_ok()
    }
}

fn segments() -> impl Strategy<Value = Vec<String>> {
    proptest::collection::vec("[a-z]{1,8}", 0..4)
}

proptest! {
    /// Under an allow root: allowed. Escaping it with `..` into the
    /// state dir: refused. A sibling sharing the root's name prefix
    /// (`work-evil` next to `work`): refused by the allow list, and
    /// (with no allow list) a sibling of the protected state dir is
    /// allowed — comparison is per component, not string prefix.
    #[test]
    fn path_guard_allow_escape_and_sibling(segs in segments()) {
        let f = path_fixture("guard");
        let allow = PathsSafetyConfig {
            allow: vec![f.work.to_string_lossy().into_owned()],
            deny: vec![],
        };
        let mut under = f.work.clone();
        for s in &segs {
            under.push(s);
        }
        prop_assert!(f.check(&allow, &under, PathAccess::Write));
        prop_assert!(f.check(&allow, &under, PathAccess::Read));

        let mut escape = f.work.join("..").join("state");
        for s in &segs {
            escape.push(s);
        }
        prop_assert!(!f.check(&allow, &escape, PathAccess::Write));
        prop_assert!(!f.check(&allow, &escape, PathAccess::Read));

        let mut sibling = f.root.join("work-evil");
        for s in &segs {
            sibling.push(s);
        }
        prop_assert!(!f.check(&allow, &sibling, PathAccess::Write));

        let none = PathsSafetyConfig::default();
        let mut state_sibling = f.root.join("state-evil");
        for s in &segs {
            state_sibling.push(s);
        }
        prop_assert!(f.check(&none, &state_sibling, PathAccess::Write));
        // Protected dirs themselves, any depth, both accesses.
        let mut in_state = f.state.clone();
        for s in &segs {
            in_state.push(s);
        }
        prop_assert!(!f.check(&none, &in_state, PathAccess::Write));
        prop_assert!(!f.check(&none, &in_state, PathAccess::Read));
        let _ = std::fs::remove_dir_all(&f.root);
    }
}

#[cfg(unix)]
proptest! {
    /// A symlinked parent inside the allow root pointing at the
    /// protected state dir is resolved and refused, at any depth.
    #[test]
    fn path_guard_symlink_escape_rejected(segs in segments()) {
        let f = path_fixture("guard-link");
        let link = f.work.join("link-to-state");
        std::os::unix::fs::symlink(&f.state, &link).unwrap();
        let allow = PathsSafetyConfig {
            allow: vec![f.work.to_string_lossy().into_owned()],
            deny: vec![],
        };
        let mut target = link.clone();
        for s in &segs {
            target.push(s);
        }
        prop_assert!(!f.check(&allow, &target, PathAccess::Write));
        prop_assert!(!f.check(&allow, &target, PathAccess::Read));
        let _ = std::fs::remove_dir_all(&f.root);
    }
}
