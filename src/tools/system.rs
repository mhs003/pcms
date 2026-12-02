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
            let target = std::fs::canonicalize(path).unwrap_or_else(|_| {
                let p = std::path::PathBuf::from(path);
                if p.is_absolute() {
                    p
                } else {
                    std::env::current_dir().map(|cwd| cwd.join(&p)).unwrap_or(p)
                }
            });
            // Longest mount-point prefix wins (nested mounts).
            let best = entries
                .iter()
                .filter(|e| {
                    let mount = e["mount_point"].as_str().unwrap_or("");
                    target.starts_with(mount)
                })
                .max_by_key(|e| e["mount_point"].as_str().unwrap_or("").len())
                .cloned();
            return match best {
                Some(entry) => crate::tools::ok_dict(serde_json::json!({
                    "path": target.to_string_lossy(),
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
    fn ram_is_decimal_gb_two_decimals() {
        // 12_360_000_000 bytes -> 12.36 GB, not 11.51 GiB.
        assert_eq!(round2(12_360_000_000.0 / 1e9), 12.36);
    }
}
