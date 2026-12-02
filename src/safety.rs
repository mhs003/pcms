//! Self-protection: tool writes must not overwrite pcms itself.
//!
//! `write_file`, `download_file` destinations and explicit
//! `take_screenshot` save paths are refused when the resolved target is
//! the running binary, or is inside (or equal to) the config dir or the
//! state dir — so a caller cannot rewrite `conf.toml` (token, safety
//! settings), the process registry/logs, or the executable through the
//! file tools.
//!
//! Resolution canonicalises the longest existing ancestor (following
//! symlinks) and lexically normalises the remainder (`.`/`..`), so
//! traversal and symlinked parents into a protected dir are caught, and
//! a sibling like `state-evil` next to `state` is not a false positive
//! (comparison is per path component). Windows comparison is
//! case-insensitive.
//!
//! Note: this is bypassable by design when
//! `[safety.shell] mode = "unrestricted"` (arbitrary shell can write
//! anywhere the user can). It is meaningful combined with the default
//! shell allowlist / read-only style configurations.

use crate::config::Config;
use crate::server::AppState;
use std::path::{Component, Path, PathBuf};

/// Refuse `path` if it resolves into a protected location.
pub fn assert_not_protected(state: &AppState, path: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    assert_not_protected_dirs(
        &state.config.config_dir,
        &state.config.state_dir,
        exe.as_deref(),
        &cwd,
        path,
    )
}

/// Same check from a bare `Config` (for blocking closures that hold
/// the config rather than the whole state).
pub fn assert_not_protected_config(config: &Config, path: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    assert_not_protected_dirs(
        &config.config_dir,
        &config.state_dir,
        exe.as_deref(),
        &cwd,
        path,
    )
}

fn assert_not_protected_dirs(
    config_dir: &Path,
    state_dir: &Path,
    exe: Option<&Path>,
    cwd: &Path,
    path: &Path,
) -> Result<(), String> {
    let target = resolve_target(cwd, path);
    for dir in [config_dir, state_dir] {
        let protected = resolve_target(cwd, dir);
        if path_eq_or_under(&target, &protected) {
            return Err(format!(
                "Refusing to write to protected pcms path: {}",
                path.display()
            ));
        }
    }
    if let Some(exe) = exe {
        let protected = resolve_target(cwd, exe);
        if paths_equal(&target, &protected) {
            return Err(format!(
                "Refusing to write to protected pcms path: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Absolute, symlink-resolved (for the existing part), lexically
/// normalised form of `path` relative to `cwd`.
fn resolve_target(cwd: &Path, path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    resolve_absolute(&abs)
}

fn resolve_absolute(abs: &Path) -> PathBuf {
    // Component-by-component resolution: symlinks are followed as they
    // are met (including a final-component symlink and broken links),
    // so a later `..` pops the *real* parent, not the lexical one.
    use std::collections::VecDeque;
    #[derive(Clone)]
    enum Comp {
        Root,
        Parent,
        Normal(std::ffi::OsString),
    }
    fn comps_of(path: &Path) -> VecDeque<Comp> {
        let mut out = VecDeque::new();
        for c in path.components() {
            match c {
                Component::RootDir => out.push_back(Comp::Root),
                Component::ParentDir => out.push_back(Comp::Parent),
                Component::CurDir => {}
                Component::Prefix(prefix) => {
                    out.push_back(Comp::Normal(prefix.as_os_str().to_os_string()))
                }
                Component::Normal(name) => out.push_back(Comp::Normal(name.to_os_string())),
            }
        }
        out
    }
    let mut queue = comps_of(abs);
    let mut cur = PathBuf::new();
    let mut expansions = 0usize;
    while let Some(comp) = queue.pop_front() {
        match comp {
            Comp::Root => cur = PathBuf::from("/"),
            Comp::Parent => {
                cur.pop();
            }
            Comp::Normal(name) => {
                cur.push(&name);
                let is_link = cur
                    .symlink_metadata()
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false);
                if is_link && expansions < 40 {
                    if let Ok(target) = std::fs::read_link(&cur) {
                        expansions += 1;
                        cur.pop();
                        if target.is_absolute() {
                            cur = PathBuf::new();
                        }
                        let mut rest = comps_of(&target);
                        rest.append(&mut queue);
                        queue = rest;
                    }
                }
            }
        }
    }
    cur
}

#[cfg(windows)]
fn components_lower(p: &Path) -> Vec<String> {
    p.components()
        .map(|c| match c {
            Component::RootDir => "/".to_string(),
            Component::CurDir => ".".to_string(),
            Component::ParentDir => "..".to_string(),
            Component::Prefix(prefix) => prefix.as_os_str().to_string_lossy().into_owned(),
            Component::Normal(s) => s.to_string_lossy().into_owned(),
        })
        .collect()
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let a: Vec<String> = components_lower(a)
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let b: Vec<String> = components_lower(b)
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        a == b
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn path_eq_or_under(target: &Path, dir: &Path) -> bool {
    #[cfg(windows)]
    {
        let t: Vec<String> = components_lower(target)
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let d: Vec<String> = components_lower(dir)
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        t.len() >= d.len() && t[..d.len()] == d[..]
    }
    #[cfg(not(windows))]
    {
        target == dir || target.starts_with(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        config: PathBuf,
        state: PathBuf,
        exe: PathBuf,
    }

    fn fixture(tag: &str) -> Fixture {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("pcms-safety-test-{}-{n}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = root.join("config");
        let state = root.join("state");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let exe = root.join("pcms-bin");
        std::fs::write(&exe, b"bin").unwrap();
        Fixture {
            root,
            config,
            state,
            exe,
        }
    }

    impl Fixture {
        fn check(&self, path: &Path) -> Result<(), String> {
            assert_not_protected_dirs(&self.config, &self.state, Some(&self.exe), &self.root, path)
        }
    }

    #[test]
    fn direct_and_nested_paths_blocked() {
        let f = fixture("direct");
        assert!(f.check(&f.config.join("conf.toml")).is_err());
        assert!(f.check(&f.state.join("procs.json")).is_err());
        assert!(f.check(&f.state.join("sub").join("deep.txt")).is_err());
        assert!(f.check(&f.config).is_err());
        assert!(f.check(&f.state).is_err());
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn traversal_blocked() {
        let f = fixture("traversal");
        assert!(f
            .check(&f.root.join("elsewhere").join("..").join("state").join("x"))
            .is_err());
        assert!(f
            .check(&f.state.join("..").join("config").join("conf.toml"))
            .is_err());
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_parent_blocked() {
        let f = fixture("symlink");
        let link = f.root.join("link-to-state");
        std::os::unix::fs::symlink(&f.state, &link).unwrap();
        assert!(f.check(&link.join("procs.json")).is_err());
        assert!(f.check(&link.join("new-sub").join("x.txt")).is_err());
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn binary_blocked() {
        let f = fixture("binary");
        assert!(f.check(&f.exe).is_err());
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn sibling_prefix_allowed() {
        let f = fixture("sibling");
        let sibling = f.root.join("state-evil");
        assert!(f.check(&sibling.join("x.txt")).is_ok());
        assert!(f.check(&f.root.join("config-backup").join("x")).is_ok());
        assert!(f.check(&f.root.join("elsewhere.txt")).is_ok());
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn relative_paths_resolved_against_cwd() {
        let f = fixture("relative");
        assert!(f.check(Path::new("state/procs.json")).is_err());
        assert!(f.check(Path::new("./config/conf.toml")).is_err());
        assert!(f.check(Path::new("notes.txt")).is_ok());
        let _ = std::fs::remove_dir_all(&f.root);
    }
}
