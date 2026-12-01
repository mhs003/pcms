//! Background-process registry (`<app dir>/.state/procs.json`).
//!
//! Keys are PID strings; values are the entry dicts from `start_process`.
//! Missing or corrupt/unparseable JSON loads as an empty registry (no error,
//! no backup attempt). Saves are atomic: serialise to `procs.tmp`, then
//! rename onto `procs.json`. GC drops entries whose PIDs are no longer
//! running (or are zombies) and deletes their temp stdout/stderr files.
//!
//! The in-memory `Popen` handles that let `get_process_output` report an
//! exit code are NOT persisted; wave 2 keeps them in the process tool
//! module, keyed by PID, alongside this registry.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: u32,
    pub command: String,
    pub stdout_path: String,
    pub stderr_path: String,
    pub started_at: String,
}

#[derive(Debug)]
pub struct ProcessRegistry {
    pub file: PathBuf,
    pub entries: HashMap<u32, ProcEntry>,
}

impl ProcessRegistry {
    /// Load from `<state_dir>/procs.json`; missing/corrupt → empty registry.
    pub fn load(state_dir: &Path) -> Self {
        let file = state_dir.join("procs.json");
        let entries = match fs::read_to_string(&file) {
            Ok(text) => serde_json::from_str::<HashMap<String, ProcEntry>>(&text)
                .map(|m| {
                    m.into_iter()
                        .filter_map(|(k, v)| k.parse::<u32>().ok().map(|pid| (pid, v)))
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => HashMap::new(),
        };
        Self { file, entries }
    }

    /// Atomic save: write `procs.tmp`, then rename onto `procs.json`.
    /// A save failure is returned to the caller, which logs it and ignores
    /// it (matching Python: `Failed to persist process registry: ...`).
    pub fn save(&self) -> Result<(), String> {
        let tmp = self.file.with_extension("tmp");
        let map: HashMap<String, &ProcEntry> = self
            .entries
            .iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let text = serde_json::to_string(&map).map_err(|e| e.to_string())?;
        fs::write(&tmp, text).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &self.file).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn insert(&mut self, entry: ProcEntry) {
        self.entries.insert(entry.pid, entry);
    }

    /// Drop an entry and delete its temp stdout/stderr files
    /// (`unlink(missing_ok=True)` semantics; delete errors ignored).
    /// Returns true if an entry was present.
    pub fn remove(&mut self, pid: u32) -> bool {
        if let Some(info) = self.entries.remove(&pid) {
            for path in [&info.stdout_path, &info.stderr_path] {
                if !path.is_empty() {
                    let _ = fs::remove_file(path);
                }
            }
            true
        } else {
            false
        }
    }

    /// Drop registry entries whose PIDs are dead; re-save only if any entry
    /// was dropped. Returns the list of dropped PIDs.
    pub fn gc_dead(&mut self) -> Vec<u32> {
        let dead: Vec<u32> = self
            .entries
            .keys()
            .copied()
            .filter(|pid| !pid_is_alive(*pid))
            .collect();
        for pid in &dead {
            self.remove(*pid);
        }
        if !dead.is_empty() {
            // Save failure is logged by the caller; GC itself must not fail.
            let _ = self.save();
        }
        dead
    }
}

/// True iff a process with this PID exists, is running, and is not a zombie.
pub fn pid_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // /proc/<pid>/stat: `pid (comm) state ppid ...` — after the
        // closing paren of the comm field (which may itself contain
        // parens/spaces), the FIRST whitespace-separated field is the
        // state (nth(0)); the second is the ppid (nth(1), used by the
        // descendant walk in tools/process.rs — do not confuse the two).
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(close) = stat.rfind(')') {
                let rest = &stat[close + 1..];
                if let Some(state) = rest.split_whitespace().next() {
                    return state != "Z";
                }
                return true;
            }
            return true;
        }
        false
    }
    #[cfg(not(unix))]
    {
        // Windows: fall back to sysinfo (heavier, but GC runs once at startup
        // and on reap paths only).
        use sysinfo::{Pid, System};
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        sys.process(Pid::from_u32(pid)).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_state_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pc-mcp-registry-test-{tag}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(pid: u32) -> ProcEntry {
        ProcEntry {
            pid,
            command: "sleep 20".to_string(),
            stdout_path: String::new(),
            stderr_path: String::new(),
            started_at: "2026-12-01T00:00:00+00:00".to_string(),
        }
    }

    #[test]
    fn missing_file_loads_empty() {
        let dir = tmp_state_dir("missing");
        let reg = ProcessRegistry::load(&dir);
        assert!(reg.entries.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_loads_empty() {
        let dir = tmp_state_dir("corrupt");
        fs::write(dir.join("procs.json"), "{not json").unwrap();
        let reg = ProcessRegistry::load(&dir);
        assert!(reg.entries.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_round_trip_is_atomic() {
        let dir = tmp_state_dir("roundtrip");
        let mut reg = ProcessRegistry::load(&dir);
        reg.insert(entry(1234));
        reg.save().unwrap();
        // No temp file left behind after a successful save.
        assert!(!dir.join("procs.tmp").exists());
        let reg2 = ProcessRegistry::load(&dir);
        assert_eq!(reg2.entries.get(&1234), Some(&entry(1234)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_deletes_temp_files() {
        let dir = tmp_state_dir("remove");
        let out = dir.join("job.out.txt");
        let err = dir.join("job.err.txt");
        fs::write(&out, "o").unwrap();
        fs::write(&err, "e").unwrap();
        let mut e = entry(42);
        e.stdout_path = out.to_string_lossy().into_owned();
        e.stderr_path = err.to_string_lossy().into_owned();
        let mut reg = ProcessRegistry::load(&dir);
        reg.insert(e);
        assert!(reg.remove(42));
        assert!(!out.exists() && !err.exists());
        assert!(!reg.remove(42));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_drops_dead_pids_keeps_live_ones() {
        let dir = tmp_state_dir("gc");
        let mut reg = ProcessRegistry::load(&dir);
        reg.insert(entry(999_999_999)); // certainly dead
        reg.insert(entry(std::process::id())); // this test process: alive
        let dead = reg.gc_dead();
        assert_eq!(dead, vec![999_999_999]);
        assert!(reg.entries.contains_key(&std::process::id()));
        assert!(!reg.entries.contains_key(&999_999_999));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pid_liveness_via_proc() {
        assert!(pid_is_alive(std::process::id()));
        assert!(!pid_is_alive(999_999_999));
        let _ = std::io::stdout().write_all(b"");
    }

    #[test]
    fn zombie_counts_as_not_alive() {
        // A child that has exited but has not been waited on is a zombie:
        // it must NOT count as alive, or get_process_output would report
        // `running: true` (and an exit code of null) for it forever.
        // (Regression test: the state field is nth(0) after the comm
        // paren, not nth(1) — nth(1) is the ppid and is never "Z".)
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .unwrap();
        let pid = child.id();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !pid_is_alive(pid),
            "exited child {pid} is a zombie, not alive"
        );
        let _ = child.wait();
    }
}
