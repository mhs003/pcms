//! Safety controls: tool gating, path policy, and self-protection.
//!
//! Tool gating ([`tool_allowed`]): `[safety.tools]` deny > allow >
//! `[safety] read_only`. Hidden tools are filtered from `tools/list`
//! and dispatch refuses them exactly like an unknown tool.
//!
//! Path policy ([`check_path`]): `[safety.paths]` deny roots win, a
//! non-empty allow list confines targets to its roots, and always-on
//! protection applies on top: writes (file writes, download
//! destinations, screenshot save paths, explicit working dirs) are
//! refused into the config dir, state dir, `~/.ssh`, `~/.gnupg`, or
//! onto the running binary; reads (`read_file`, `list_directory`)
//! are refused from `~/.ssh`, `~/.gnupg`, `conf.toml` itself (it
//! holds the token), and the state dir (audit/registry/logs are
//! sensitive). So a caller cannot rewrite or read `conf.toml`, the
//! process registry/logs, or the executable through the file tools.
//!
//! Honest limitation: shell allowlist argv paths are NOT path-checked
//! (only an explicit `working_dir` is); an allowlisted `cp`/`cat` can
//! still touch files the file tools would refuse, and unrestricted
//! shell bypasses path policy entirely. Path policy is meaningful
//! combined with read-only mode / tool deny lists / shell deny.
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

use crate::config::{Config, PathsSafetyConfig, SafetyConfig, ShellMode};
use crate::server::AppState;
use std::path::{Component, Path, PathBuf};

/// Tools allowed in `[safety] read_only` mode.
pub const READ_ONLY_TOOLS: &[&str] = &[
    "read_file",
    "list_directory",
    "system_info",
    "get_process_output",
    "search_files",
    "file_stat",
    "list_processes",
    "disk_usage",
    "get_agent_skills",
];

/// True iff `name` is visible/callable under the tool gate.
/// Precedence: deny > allow (non-empty = only listed) > read_only.
pub fn tool_allowed(safety: &SafetyConfig, name: &str) -> bool {
    if safety.tools.deny.iter().any(|t| t == name) {
        return false;
    }
    if !safety.tools.allow.is_empty() {
        return safety.tools.allow.iter().any(|t| t == name);
    }
    if safety.read_only {
        return READ_ONLY_TOOLS.contains(&name);
    }
    true
}

/// One-line safety posture summary (no token, no paths): startup log
/// and `pcms status`.
pub fn posture_summary(config: &Config) -> String {
    let safety = &config.safety;
    let shell = match safety.shell.mode {
        ShellMode::Allowlist => "allowlist",
        ShellMode::Unrestricted => "unrestricted",
        ShellMode::Deny => "deny",
    };
    let defs = crate::tools::tool_defs();
    let visible = defs.iter().filter(|d| tool_allowed(safety, d.name)).count();
    format!(
        "safety posture: read_only={} shell={shell} tools_visible={visible}/{} \
         paths_allow_roots={} paths_deny_roots={} network_allow_private={} audit={}",
        safety.read_only,
        defs.len(),
        safety.paths.allow.len(),
        safety.paths.deny.len(),
        safety.network.allow_private,
        if safety.audit.enabled {
            "enabled"
        } else {
            "disabled"
        },
    )
}

/// Whether a path target is being read or written; the always-on
/// protected set differs (see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccess {
    Read,
    Write,
}

fn expand_home(home: &Path, root: &str) -> PathBuf {
    if root == "~" {
        home.to_path_buf()
    } else if let Some(rest) = root.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(root)
    }
}

/// Apply `[safety.paths]` plus always-on protection to `path`.
pub fn check_path(state: &AppState, path: &Path, access: PathAccess) -> Result<(), String> {
    check_path_config(&state.config, path, access)
}

/// Same check from a bare `Config` (blocking closures).
pub fn check_path_config(config: &Config, path: &Path, access: PathAccess) -> Result<(), String> {
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    check_path_dirs(
        &config.safety.paths,
        &config.config_dir,
        &config.state_dir,
        &config.home_dir,
        exe.as_deref(),
        &cwd,
        path,
        access,
    )
}

/// [`check_path_config`] with every directory injected: the pure
/// decision function behind the path guard (property-tested in
/// `tests/property.rs`). `exe` is the running binary to protect
/// (`None` skips that one check); `cwd` resolves relative targets.
#[allow(clippy::too_many_arguments)]
pub fn check_path_dirs(
    paths: &PathsSafetyConfig,
    config_dir: &Path,
    state_dir: &Path,
    home: &Path,
    exe: Option<&Path>,
    cwd: &Path,
    path: &Path,
    access: PathAccess,
) -> Result<(), String> {
    let target = resolve_target(cwd, path);
    let verb = match access {
        PathAccess::Read => "read",
        PathAccess::Write => "write to",
    };
    // Always-on protection.
    let ssh = resolve_target(cwd, &home.join(".ssh"));
    let gnupg = resolve_target(cwd, &home.join(".gnupg"));
    let state = resolve_target(cwd, state_dir);
    let mut protected_dirs: Vec<PathBuf> = vec![ssh, gnupg, state];
    if access == PathAccess::Write {
        protected_dirs.push(resolve_target(cwd, config_dir));
    }
    for dir in &protected_dirs {
        if path_eq_or_under(&target, dir) {
            return Err(format!(
                "Refusing to {verb} protected pcms path: {}",
                path.display()
            ));
        }
    }
    if access == PathAccess::Read {
        let conf = resolve_target(cwd, &config_dir.join(crate::config::CONFIG_FILE_NAME));
        if paths_equal(&target, &conf) {
            return Err(format!(
                "Refusing to {verb} protected pcms path: {}",
                path.display()
            ));
        }
    }
    if access == PathAccess::Write {
        if let Some(exe) = exe {
            if paths_equal(&target, &resolve_target(cwd, exe)) {
                return Err(format!(
                    "Refusing to {verb} protected pcms path: {}",
                    path.display()
                ));
            }
        }
    }
    // User deny roots win over allow roots.
    for root in &paths.deny {
        let root = resolve_target(cwd, &expand_home(home, root));
        if path_eq_or_under(&target, &root) {
            return Err(format!(
                "Refusing to {verb} path denied by [safety.paths]: {}",
                path.display()
            ));
        }
    }
    if !paths.allow.is_empty() {
        let allowed = paths.allow.iter().any(|root| {
            let root = resolve_target(cwd, &expand_home(home, root));
            path_eq_or_under(&target, &root)
        });
        if !allowed {
            return Err(format!(
                "Refusing to {verb} path outside [safety.paths] allow roots: {}",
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
            check_path_dirs(
                &PathsSafetyConfig::default(),
                &self.config,
                &self.state,
                &self.root,
                Some(&self.exe),
                &self.root,
                path,
                PathAccess::Write,
            )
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

    fn check_access(
        f: &Fixture,
        paths: &PathsSafetyConfig,
        path: &Path,
        access: PathAccess,
    ) -> Result<(), String> {
        // Fixture root doubles as home, so ~/.ssh is <root>/.ssh.
        check_path_dirs(
            paths,
            &f.config,
            &f.state,
            &f.root,
            Some(&f.exe),
            &f.root,
            path,
            access,
        )
    }

    #[test]
    fn read_protection_covers_ssh_gnupg_conf_and_state() {
        let f = fixture("read-protect");
        let none = PathsSafetyConfig::default();
        for target in [
            f.root.join(".ssh").join("id_ed25519"),
            f.root.join(".gnupg").join("secring.gpg"),
            f.config.join("conf.toml"),
            f.state.join("audit.log"),
            f.state.join("procs.json"),
        ] {
            assert!(
                check_access(&f, &none, &target, PathAccess::Read).is_err(),
                "read {} must be refused",
                target.display()
            );
            assert!(
                check_access(&f, &none, &target, PathAccess::Write).is_err(),
                "write {} must be refused",
                target.display()
            );
        }
        // Other config-dir files are readable; ordinary files fine.
        assert!(check_access(&f, &none, &f.config.join("notes.txt"), PathAccess::Read).is_ok());
        assert!(check_access(&f, &none, &f.root.join("ok.txt"), PathAccess::Read).is_ok());
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn path_allow_and_deny_roots() {
        let f = fixture("path-roots");
        let allowed_dir = f.root.join("work");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        let paths = PathsSafetyConfig {
            allow: vec![allowed_dir.to_string_lossy().into_owned()],
            deny: vec![allowed_dir.join("secret").to_string_lossy().into_owned()],
        };
        assert!(check_access(&f, &paths, &allowed_dir.join("a.txt"), PathAccess::Write).is_ok());
        // Deny wins inside the allow root.
        assert!(check_access(
            &f,
            &paths,
            &allowed_dir.join("secret").join("a.txt"),
            PathAccess::Read
        )
        .is_err());
        // Outside every allow root.
        assert!(check_access(&f, &paths, &f.root.join("elsewhere.txt"), PathAccess::Read).is_err());
        // ~/ expansion in roots.
        let home_paths = PathsSafetyConfig {
            allow: vec!["~/work".to_string()],
            deny: vec![],
        };
        assert!(check_access(
            &f,
            &home_paths,
            &allowed_dir.join("a.txt"),
            PathAccess::Read
        )
        .is_ok());
        let _ = std::fs::remove_dir_all(&f.root);
    }

    #[test]
    fn tool_gate_precedence() {
        let mut safety = SafetyConfig::default();
        assert!(tool_allowed(&safety, "shell_exec"));
        safety.read_only = true;
        assert!(tool_allowed(&safety, "read_file"));
        assert!(!tool_allowed(&safety, "shell_exec"));
        assert!(!tool_allowed(&safety, "write_file"));
        // Allow beats read_only.
        safety.tools.allow = vec!["write_file".to_string()];
        assert!(tool_allowed(&safety, "write_file"));
        assert!(!tool_allowed(&safety, "read_file"));
        // Deny beats allow.
        safety.tools.deny = vec!["write_file".to_string()];
        assert!(!tool_allowed(&safety, "write_file"));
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
