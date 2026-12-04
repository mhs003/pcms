//! `system_info` (spec §5.5), plus `list_processes` / `disk_usage`.
//!
//! Runs on a blocking thread (`spawn_blocking`): `cpu_percent` blocks for
//! 1 s sampling, exactly like Python's `psutil.cpu_percent(interval=1)`.
//! RAM is decimal gigabytes (`round(bytes / 1e9, 2)`), NOT GiB. GPU via
//! `nvidia-smi` (5 s timeout); if it is missing, fails, times out, or any
//! line fails to parse, the whole GPU step is silently skipped → `"gpu": []`.

use crate::screen::round_half_even;
use crate::server::AppState;
use crate::tools::ToolResult;
use serde_json::Value;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::Duration;
use sysinfo::System;

fn round2(x: f64) -> f64 {
    round_half_even(x * 100.0) / 100.0
}

fn gpu_info() -> Vec<Value> {
    let mut child = match Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,memory.total,memory.used,utilization.gpu,temperature.gpu",
            "--format=csv,noheader,nounits",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let stdout = child.stdout.take();
    // Poll try_wait for up to 5 s; kill on timeout.
    let mut waited = Duration::from_secs(0);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if waited >= Duration::from_secs(5) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return vec![];
                }
                std::thread::sleep(Duration::from_millis(50));
                waited += Duration::from_millis(50);
            }
            Err(_) => break None,
        }
    };
    let Some(status) = status else { return vec![] };
    if !status.success() {
        return vec![];
    }
    let mut text = String::new();
    if let Some(mut out) = stdout {
        if out.read_to_string(&mut text).is_err() {
            return vec![];
        }
    }
    // One malformed line abandons the whole GPU list (spec §5.5).
    let mut gpus = Vec::new();
    for line in text.trim().split('\n') {
        let parts: Vec<&str> = line.split(',').map(|x| x.trim()).collect();
        if parts.len() != 5 {
            return vec![];
        }
        let parsed: Option<(i64, i64, i64, i64)> = (|| {
            Some((
                parts[1].parse().ok()?,
                parts[2].parse().ok()?,
                parts[3].parse().ok()?,
                parts[4].parse().ok()?,
            ))
        })();
        let Some((total, used, util, temp)) = parsed else {
            return vec![];
        };
        gpus.push(serde_json::json!({
            "name": parts[0],
            "vram_total_mb": total,
            "vram_used_mb": used,
            "utilization_pct": util,
            "temp_c": temp,
        }));
    }
    gpus
}

/// Kernel version string from `libc::uname` (`version` field) — the same
/// text Python's `platform.version()` returns. `sysinfo`'s `os_version()`
/// is empty on this host, so the uname field is used on Unix instead.
#[cfg(unix)]
fn os_version() -> String {
    unsafe {
        let mut uts: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut uts) == 0 {
            let cstr = std::ffi::CStr::from_ptr(uts.version.as_ptr());
            return cstr.to_string_lossy().into_owned();
        }
    }
    System::os_version().unwrap_or_default()
}

#[cfg(not(unix))]
fn os_version() -> String {
    System::os_version().unwrap_or_default()
}

fn build_info() -> Value {
    let mut sys = System::new();
    sys.refresh_cpu_all();
    std::thread::sleep(Duration::from_secs(1));
    sys.refresh_cpu_all();
    sys.refresh_memory();
    let total = sys.total_memory();
    let used = sys.used_memory();
    let ram_percent = if total > 0 {
        used as f64 / total as f64 * 100.0
    } else {
        0.0
    };
    serde_json::json!({
        "hostname": System::host_name().unwrap_or_default(),
        "os": System::name().unwrap_or_default(),
        "os_version": os_version(),
        "architecture": System::cpu_arch(),
        "cpu_count_logical": sys.cpus().len(),
        "cpu_count_physical": System::physical_core_count(),
        "cpu_percent": sys.global_cpu_usage(),
        "ram_total_gb": round2(total as f64 / 1e9),
        "ram_used_gb": round2(used as f64 / 1e9),
        "ram_percent": ram_percent,
        "gpu": gpu_info(),
        "server_version": crate::VERSION,
    })
}

pub async fn run(_args: &Value, _state: &AppState) -> ToolResult {
    let info = tokio::task::spawn_blocking(build_info)
        .await
        .map_err(|e| crate::tools::ToolError(format!("system_info failed: {e}")))?;
    crate::tools::ok_dict(info)
}

/// `list_processes`: pid/name/cpu/memory/start_time for every running
/// process, sorted by pid, paginated. CPU usage needs two samples,
/// so the process table is refreshed twice 200 ms apart. Command
/// lines and exe paths are deliberately not reported.
pub async fn list_processes(args: &Value, state: &AppState) -> ToolResult {
    let (offset, limit) = match crate::tools::pagination(args, Some(100), Some(1000)) {
        Ok(v) => v,
        Err(msg) => return crate::tools::err_dict(state.redactor.sanitize(&msg)),
    };
    let out = tokio::task::spawn_blocking(move || {
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        std::thread::sleep(Duration::from_millis(200));
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let mut processes: Vec<Value> = sys
            .processes()
            .values()
            .map(|p| {
                serde_json::json!({
                    "pid": p.pid().as_u32(),
                    "name": p.name().to_string_lossy(),
                    "cpu_percent": p.cpu_usage(),
                    "memory_bytes": p.memory(),
                    "start_time": p.start_time(),
                })
            })
            .collect();
        processes.sort_by_key(|p| p["pid"].as_u64().unwrap_or(0));
        let total = processes.len();
        let (page_items, next_offset) = crate::tools::page(processes, offset, limit);
        crate::tools::ok_dict(serde_json::json!({
            "count": page_items.len(),
            "total": total,
            "processes": page_items,
            "truncated": false,
            "next_offset": next_offset,
        }))
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("list_processes failed: {e}")))?;
    out
}

/// Normalise a path or mount point for `disk_usage` matching.
///
/// Windows `canonicalize` returns verbatim paths (`\\?\C:\...`,
/// `\\?\UNC\server\share\...`) while `sysinfo` mount points are plain
/// (`C:\`), so both sides go through this before comparing: strip the
/// verbatim prefix (UNC verbatim becomes `\\server\share` form), turn a
/// bare drive (`C:`) into its root (`C:\`), case-fold the drive letter,
/// and use `/` as the separator for drive/UNC paths. Unix paths pass
/// through unchanged (a backslash is a valid Unix filename character).
fn normalize_mount_path(path: &str) -> String {
    // Verbatim UNC: \\?\UNC\server\share\... -> \\server\share\...
    // (the UNC marker itself is case-insensitive on Windows).
    let stripped: String = if path.len() >= 8 && path[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
        format!(r"\\{}", &path[8..])
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    };
    let bytes = stripped.as_bytes();
    let is_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let is_unc = stripped.starts_with(r"\\");
    if is_drive {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = stripped[2..].replace('\\', "/");
        if rest.is_empty() {
            format!("{drive}:/")
        } else if rest.starts_with('/') {
            format!("{drive}:{rest}")
        } else {
            // Drive-relative (C:foo): treat as under the drive root.
            format!("{drive}:/{rest}")
        }
    } else if is_unc {
        stripped.replace('\\', "/")
    } else {
        stripped
    }
}

/// True when normalised `target` is the normalised `mount` itself or
/// lies under it on a path-segment boundary (`C:/foo` is not under a
/// `C:/fo` mount; everything is under `/`).
fn mount_contains(mount: &str, target: &str) -> bool {
    let mount = normalize_mount_path(mount);
    let target = normalize_mount_path(target);
    // Compare without a trailing separator, except for roots (`/`,
    // `C:/`) where the separator is the whole point.
    let mount = mount.trim_end_matches('/');
    let mount = if mount.is_empty() { "/" } else { mount };
    if target == mount {
        return true;
    }
    if mount.ends_with('/') {
        // Root mount (/ or C:/ after trim C: handled below).
        return target.starts_with(mount);
    }
    if mount.len() == 2 && mount.as_bytes()[1] == b':' {
        // Drive root, trimmed from C:/ to C:.
        return target.starts_with(&format!("{mount}/"));
    }
    target.starts_with(&format!("{mount}/"))
}

/// Index of the longest mount point containing `target`, if any
/// (nested mounts: `/home` beats `/` for `/home/user`).
fn best_mount_index<'a>(mounts: impl Iterator<Item = &'a str>, target: &str) -> Option<usize> {
    mounts
        .enumerate()
        .filter(|(_, mount)| mount_contains(mount, target))
        .max_by_key(|(_, mount)| normalize_mount_path(mount).len())
        .map(|(i, _)| i)
}

/// `disk_usage`: every mounted filesystem, or only the one containing
/// `path` (longest mount-point prefix match) when a path is given.
pub async fn disk_usage(args: &Value, state: &AppState) -> ToolResult {
    let path = match crate::tools::arg_opt_str_checked(args, "path") {
        Ok(v) => v.map(|s| s.to_string()),
        Err(msg) => return crate::tools::err_dict(state.redactor.sanitize(&msg)),
    };
    if let Some(path) = &path {
        if let Err(msg) = crate::safety::check_path(
            state,
            std::path::Path::new(path),
            crate::safety::PathAccess::Read,
        ) {
            return crate::tools::err_dict(state.redactor.sanitize(&msg));
        }
    }
    let redactor = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        let disks = sysinfo::Disks::new_with_refreshed_list();
        let mut entries: Vec<Value> = disks
            .iter()
            .map(|d| {
                let total = d.total_space();
                let available = d.available_space();
                serde_json::json!({
                    "name": d.name().to_string_lossy(),
                    "mount_point": d.mount_point().to_string_lossy(),
                    "file_system": d.file_system().to_string_lossy(),
                    "total_bytes": total,
                    "available_bytes": available,
                    "used_bytes": total.saturating_sub(available),
                })
            })
            .collect();
        entries.sort_by(|a, b| {
            a["mount_point"]
                .as_str()
                .unwrap_or("")
                .cmp(b["mount_point"].as_str().unwrap_or(""))
        });
        if let Some(path) = &path {
            // A bare drive (C:) is drive-relative on Windows, not the
            // root; canonicalize would resolve it against the server's
            // cwd on that drive. The caller means the drive root.
            let bare_drive = {
                let b = path.as_bytes();
                b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
            };
            let target = if bare_drive {
                format!("{path}\\")
            } else {
                std::fs::canonicalize(path)
                    .unwrap_or_else(|_| {
                        let p = std::path::PathBuf::from(path);
                        if p.is_absolute() {
                            p
                        } else {
                            std::env::current_dir().map(|cwd| cwd.join(&p)).unwrap_or(p)
                        }
                    })
                    .to_string_lossy()
                    .into_owned()
            };
            // Longest mount-point prefix wins (nested mounts), after
            // normalising both sides (Windows verbatim prefixes, bare
            // drives, drive-letter case, separators).
            let best = best_mount_index(
                entries
                    .iter()
                    .map(|e| e["mount_point"].as_str().unwrap_or("")),
                &target,
            )
            .map(|i| entries[i].clone());
            return match best {
                Some(entry) => crate::tools::ok_dict(serde_json::json!({
                    "path": target,
                    "disks": [entry],
                })),
                None => crate::tools::err_dict(
                    redactor.sanitize(&format!("No filesystem found for path: {path}")),
                ),
            };
        }
        crate::tools::ok_dict(serde_json::json!({ "disks": entries }))
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("disk_usage failed: {e}")))?;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_has_all_fields() {
        let info = build_info();
        for key in [
            "hostname",
            "os",
            "os_version",
            "architecture",
            "cpu_count_logical",
            "cpu_count_physical",
            "cpu_percent",
            "ram_total_gb",
            "ram_used_gb",
            "ram_percent",
            "gpu",
            "server_version",
        ] {
            assert!(info.get(key).is_some(), "missing field {key}");
        }
        assert!(info["gpu"].is_array());
        assert_eq!(info["server_version"], crate::VERSION);
        assert!(info["ram_total_gb"].as_f64().unwrap() > 0.0);
    }

    #[test]
    fn os_version_is_kernel_version_string() {
        // Wave-1 bug: sysinfo's os_version() is "" on this host. The fix
        // reads libc::uname's version field, like platform.version().
        let info = build_info();
        let v = info["os_version"].as_str().unwrap();
        assert!(!v.is_empty(), "os_version must not be empty");
    }

    #[test]
    fn disk_mount_matching_windows_paths() {
        // canonicalize() on Windows yields verbatim paths; sysinfo
        // mount points are plain. Both sides must normalise together.
        assert!(mount_contains(r"C:\", r"\\?\C:\Users\bruce"));
        assert!(mount_contains(r"C:\", r"C:\Users"));
        assert!(mount_contains(r"C:\", "C:"));
        assert!(mount_contains(r"c:\", r"C:\Users"));
        assert!(mount_contains(r"C:\", r"c:\users"));
        assert!(mount_contains("C:/", r"C:\Users"));
        assert!(!mount_contains(r"D:\", r"\\?\C:\Users"));
        // UNC: verbatim and plain forms are the same share.
        assert!(mount_contains(
            r"\\server\share\",
            r"\\?\UNC\server\share\dir\file"
        ));
        assert!(mount_contains(r"\\server\share", r"\\server\share\dir"));
        assert!(!mount_contains(r"\\server\share", r"\\server\share2\dir"));
        // Segment boundary: C:\foo is not under mount C:\fo.
        assert!(!mount_contains(r"C:\fo", r"C:\foo\bar"));
        assert!(mount_contains(r"C:\fo", r"C:\fo\bar"));
        assert!(mount_contains(r"C:\fo", r"C:\fo"));
    }

    #[test]
    fn disk_mount_matching_unix_paths() {
        assert!(mount_contains("/", "/home/user"));
        assert!(mount_contains("/home", "/home/user"));
        assert!(mount_contains("/home/", "/home/user"));
        assert!(!mount_contains("/home", "/home2/user"));
        assert!(!mount_contains("/home", "/etc"));
        // Longest mount wins for nested mounts.
        let mounts = ["/", "/home", "/home/user/data"];
        assert_eq!(
            best_mount_index(mounts.iter().copied(), "/home/user/data/x"),
            Some(2)
        );
        assert_eq!(
            best_mount_index(mounts.iter().copied(), "/home/user/x"),
            Some(1)
        );
        assert_eq!(best_mount_index(mounts.iter().copied(), "/etc"), Some(0));
        // Windows drive selection among several mounts.
        let drives = [r"C:\", r"D:\", r"E:\"];
        assert_eq!(
            best_mount_index(drives.iter().copied(), r"\\?\D:\games"),
            Some(1)
        );
        assert_eq!(best_mount_index(drives.iter().copied(), "e:"), Some(2));
        assert_eq!(best_mount_index(drives.iter().copied(), r"F:\"), None);
    }

    #[test]
    fn ram_is_decimal_gb_two_decimals() {
        // 12_360_000_000 bytes -> 12.36 GB, not 11.51 GiB.
        assert_eq!(round2(12_360_000_000.0 / 1e9), 12.36);
    }
}
