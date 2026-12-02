//! Background-process registry (`<state dir>/procs.json`).
//!
//! Keys are PID strings; values are the entry dicts from `start_process`.
//! A missing file loads as an empty registry. A corrupt file is renamed
//! aside to a timestamped `procs.json.<ts>.bak` and the previous good
//! copy (`procs.json.bak`, refreshed on every save) is loaded instead.
//! Loaded entries are validated (key PID == entry PID, PID > 1, output
//! paths are `pcms-*.out.txt` / `pcms-*.err.txt` directly in the temp
//! dir, `started_at` parses) and invalid ones are dropped, so a crafted
//! registry can never make `remove` unlink arbitrary files; `remove`
//! re-validates the paths before unlinking. Saves are atomic: serialise
//! to a unique temp file, fsync, copy the current file to
//! `procs.json.bak`, then rename onto `procs.json`. GC drops entries
//! whose PIDs are no longer running (or are zombies) and deletes their
//! temp stdout/stderr files.
//!
//! The in-memory `Popen` handles that let `get_process_output` report an
//! exit code are NOT persisted; wave 2 keeps them in the process tool
//! module, keyed by PID, alongside this registry.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: u32,
    pub command: String,
    pub stdout_path: String,
    pub stderr_path: String,
    pub started_at: String,
    /// Process start time captured at `start_process` spawn, used to
    /// detect PID reuse: a live PID whose current start time differs
    /// is a different process and must never be killed or reported as
    /// the tracked job. Unix: `/proc/<pid>/stat` field 22
    /// (`starttime`, clock ticks since boot). Windows: sysinfo
    /// `start_time()` (seconds since the Unix epoch) — the unit
    /// differs by platform, but the value is only ever compared
    /// against a fresh reading on the same platform. `None` for
    /// entries written before this field existed (legacy registries
    /// still load); kill fails closed for those.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time_ticks: Option<u64>,
}

#[derive(Debug)]
pub struct ProcessRegistry {
    pub file: PathBuf,
    pub entries: HashMap<u32, ProcEntry>,
}

impl ProcessRegistry {
    /// Load from `<state_dir>/procs.json`. Missing → empty. Corrupt →
    /// renamed to a timestamped `.bak`, then `procs.json.bak` (the
    /// previous good copy) is tried. Invalid entries are dropped.
    pub fn load(state_dir: &Path) -> Self {
        let file = state_dir.join("procs.json");
        let entries = match fs::read_to_string(&file) {
            Ok(text) => match parse_entries(&text) {
                Some(entries) => entries,
                None => {
                    // Corrupt: preserve it aside (never silently
                    // overwrite the evidence) and fall back to the
                    // previous good copy.
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let aside = state_dir.join(format!("procs.json.{stamp}.bak"));
                    let _ = fs::rename(&file, &aside);
                    fs::read_to_string(state_dir.join("procs.json.bak"))
                        .ok()
                        .and_then(|text| parse_entries(&text))
                        .unwrap_or_default()
                }
            },
            Err(_) => HashMap::new(),
        };
        Self { file, entries }
    }

    /// Atomic save: write a unique temp file in the state dir, fsync
    /// it, copy the current `procs.json` to `procs.json.bak`, then
    /// rename the temp onto `procs.json`. A save failure is returned
    /// to the caller, which logs it and ignores it (matching Python:
    /// `Failed to persist process registry: ...`).
    pub fn save(&self) -> Result<(), String> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let map: HashMap<String, &ProcEntry> = self
            .entries
            .iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        let text = serde_json::to_string(&map).map_err(|e| e.to_string())?;
        let dir = self.file.parent().unwrap_or(Path::new("."));
        let mut attempt = 0;
        let tmp = loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = dir.join(format!("procs.json.tmp-{}-{n}", std::process::id()));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(mut f) => {
                    let write = f.write_all(text.as_bytes()).and_then(|()| f.sync_all());
                    if let Err(e) = write {
                        drop(f);
                        let _ = fs::remove_file(&candidate);
                        return Err(e.to_string());
                    }
                    break candidate;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                    attempt += 1;
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        // Refresh the backup from the file being replaced. A missing
        // current file (first save) is fine; any other copy failure
        // aborts the save rather than losing the fallback.
        match fs::copy(&self.file, dir.join("procs.json.bak")) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e.to_string());
            }
        }
        if let Err(e) = fs::rename(&tmp, &self.file) {
            let _ = fs::remove_file(&tmp);
            return Err(e.to_string());
        }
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
            // Re-validate before unlinking: an entry inserted without
            // going through load validation must not be able to delete
            // arbitrary files.
            for (path, suffix) in [
                (&info.stdout_path, ".out.txt"),
                (&info.stderr_path, ".err.txt"),
            ] {
                if valid_output_path(path, suffix) {
                    let _ = fs::remove_file(path);
                }
            }
            true
        } else {
            false
        }
    }

    /// Drop registry entries whose PIDs are dead — or whose PID was
    /// reused by a different process (start-time mismatch); re-save
    /// only if any entry was dropped. Legacy entries without a start
    /// time are kept while their PID is alive (identity unverifiable,
    /// but output may still be read; kill fails closed for them) and
    /// dropped once dead. Returns the list of dropped PIDs.
    pub fn gc_dead(&mut self) -> Vec<u32> {
        let dead: Vec<u32> = self
            .entries
            .values()
            .filter(|e| entry_is_dead(e))
            .map(|e| e.pid)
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

/// True iff `path` is a job output file this server could have
/// created: directly in the system temp dir, named `pcms-*<suffix>`.
fn valid_output_path(path: &str, suffix: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let p = Path::new(path);
    let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !name.starts_with("pcms-") || !name.ends_with(suffix) || name.len() <= 5 + suffix.len() {
        return false;
    }
    let Some(parent) = p.parent() else {
        return false;
    };
    let temp = std::env::temp_dir();
    // Canonicalise both sides when possible (temp dir may be a symlink,
    // e.g. /tmp on macOS); fall back to lexical comparison.
    let canon = |q: &Path| fs::canonicalize(q).unwrap_or_else(|_| q.to_path_buf());
    canon(parent) == canon(&temp)
}

/// Validate one loaded entry against its registry key.
fn entry_valid(key_pid: u32, entry: &ProcEntry) -> bool {
    key_pid == entry.pid
        && entry.pid > 1
        && valid_output_path(&entry.stdout_path, ".out.txt")
        && valid_output_path(&entry.stderr_path, ".err.txt")
        && chrono::DateTime::parse_from_rfc3339(&entry.started_at).is_ok()
}

/// Parse registry JSON, dropping invalid entries. `None` only when the
/// JSON itself is corrupt/unparseable.
fn parse_entries(text: &str) -> Option<HashMap<u32, ProcEntry>> {
    let map: HashMap<String, ProcEntry> = serde_json::from_str(text).ok()?;
    Some(
        map.into_iter()
            .filter_map(|(k, v)| {
                let pid = k.parse::<u32>().ok()?;
                entry_valid(pid, &v).then_some((pid, v))
            })
            .collect(),
    )
}

/// Parse `starttime` (field 22) out of a `/proc/<pid>/stat` line.
/// Fields after the comm field: comm is parenthesised and may itself
/// contain spaces and parens, so split after the LAST `)`. The fields
/// following comm start at field 3 (state), so field 22 is index 19
/// of the whitespace-split remainder.
pub fn parse_start_time_ticks(stat: &str) -> Option<u64> {
    let close = stat.rfind(')')?;
    stat[close + 1..]
        .split_whitespace()
        .nth(19)
        .and_then(|f| f.parse::<u64>().ok())
}

/// Current start time of `pid` in the same unit [`ProcEntry`] stores
/// (see its field docs), or `None` if it cannot be read (process
/// gone, or — Windows — not in the process table).
pub fn process_start_time_ticks(pid: u32) -> Option<u64> {
    #[cfg(unix)]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_start_time_ticks(&stat)
    }
    #[cfg(not(unix))]
    {
        use sysinfo::{Pid, System};
        let mut sys = System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        sys.process(Pid::from_u32(pid)).map(|p| p.start_time())
    }
}

/// True iff the entry's PID is alive AND its current start time
/// matches the captured one — i.e. it is still the same process.
/// Legacy entries (`None`) are never "the same process" by this
/// check: identity is unverifiable, so kill must fail closed.
pub fn entry_is_same_process(entry: &ProcEntry) -> bool {
    pid_is_alive(entry.pid)
        && entry.start_time_ticks.is_some()
        && entry.start_time_ticks == process_start_time_ticks(entry.pid)
}

/// True iff the tracked job should be reported as running: PID alive
/// and not provably reused. A legacy entry with a live PID counts as
/// running (its output stays readable; only kill fails closed).
pub fn entry_is_running(entry: &ProcEntry) -> bool {
    if !pid_is_alive(entry.pid) {
        return false;
    }
    match entry.start_time_ticks {
        None => true,
        Some(ticks) => process_start_time_ticks(entry.pid) == Some(ticks),
    }
}

/// True iff GC should drop the entry: PID dead, or alive but reused
/// (start-time mismatch). Legacy entries drop only when dead.
fn entry_is_dead(entry: &ProcEntry) -> bool {
    !entry_is_running(entry)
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
        let tmp = std::env::temp_dir();
        ProcEntry {
            pid,
            command: "sleep 20".to_string(),
            stdout_path: tmp
                .join(format!("pcms-test-{pid}.out.txt"))
                .to_string_lossy()
                .into_owned(),
            stderr_path: tmp
                .join(format!("pcms-test-{pid}.err.txt"))
                .to_string_lossy()
                .into_owned(),
            started_at: "2026-12-01T00:00:00+00:00".to_string(),
            start_time_ticks: None,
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
    fn corrupt_file_loads_empty_and_is_renamed_aside() {
        let dir = tmp_state_dir("corrupt");
        fs::write(dir.join("procs.json"), "{not json").unwrap();
        let reg = ProcessRegistry::load(&dir);
        assert!(reg.entries.is_empty());
        assert!(!dir.join("procs.json").exists());
        let aside: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("procs.json.") && n.ends_with(".bak")
            })
            .collect();
        assert_eq!(aside.len(), 1, "corrupt file preserved aside");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_main_recovers_from_bak() {
        let dir = tmp_state_dir("corrupt-bak");
        let mut reg = ProcessRegistry::load(&dir);
        reg.insert(entry(1234));
        reg.save().unwrap();
        // Second save refreshes .bak with the 1234 state.
        reg.insert(entry(2345));
        reg.save().unwrap();
        assert!(dir.join("procs.json.bak").exists());
        fs::write(dir.join("procs.json"), "{corrupt").unwrap();
        let reg2 = ProcessRegistry::load(&dir);
        assert!(reg2.entries.contains_key(&1234), "bak state recovered");
        assert!(!reg2.entries.contains_key(&2345));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malicious_entry_dropped_and_victim_survives() {
        let dir = tmp_state_dir("malicious");
        let victim = dir.join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        let tmp = std::env::temp_dir();
        let good_out = tmp.join("pcms-test-777.out.txt");
        let text = format!(
            r#"{{"777":{{"pid":777,"command":"x","stdout_path":"{}","stderr_path":"{}","started_at":"2026-12-01T00:00:00+00:00"}},"888":{{"pid":999,"command":"x","stdout_path":"{}","stderr_path":"{}","started_at":"2026-12-01T00:00:00+00:00"}},"1":{{"pid":1,"command":"x","stdout_path":"{}","stderr_path":"{}","started_at":"not-a-date"}}}}"#,
            victim.display(),
            tmp.join("pcms-test-777.err.txt").display(),
            good_out.display(),
            tmp.join("pcms-test-888.err.txt").display(),
            good_out.display(),
            tmp.join("pcms-test-1.err.txt").display(),
        );
        fs::write(dir.join("procs.json"), text).unwrap();
        let mut reg = ProcessRegistry::load(&dir);
        assert!(reg.entries.is_empty(), "all crafted entries dropped");
        assert!(victim.exists());
        // Even a directly-inserted entry cannot unlink outside the
        // pcms-*.out/err.txt temp pattern via remove().
        let mut e = entry(4242);
        e.stdout_path = victim.to_string_lossy().into_owned();
        reg.insert(e);
        assert!(reg.remove(4242));
        assert!(victim.exists(), "remove() re-validates paths");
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
        assert!(fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains(".tmp-")));
        let reg2 = ProcessRegistry::load(&dir);
        assert_eq!(reg2.entries.get(&1234), Some(&entry(1234)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_deletes_temp_files() {
        let dir = tmp_state_dir("remove");
        let out = std::env::temp_dir().join("pcms-registry-remove-test.out.txt");
        let err = std::env::temp_dir().join("pcms-registry-remove-test.err.txt");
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
    fn parse_start_time_ticks_with_parens_and_spaces_in_comm() {
        // comm = "weird ) name (x" — contains spaces and both parens.
        // Fields after comm: state(3) ppid(4) ... starttime is field
        // 22, i.e. the 20th token after the closing paren.
        let mut fields: Vec<String> = vec!["S".into(), "1".into()];
        fields.extend((5..22).map(|n| n.to_string())); // fields 5..=21
        fields.push("424242".into()); // field 22: starttime
        fields.push("999".into());
        let stat = format!("1234 (weird ) name (x) {}", fields.join(" "));
        assert_eq!(parse_start_time_ticks(&stat), Some(424242));
        assert_eq!(parse_start_time_ticks("1234 (sleep) S 1 2"), None);
        assert_eq!(parse_start_time_ticks("no parens here"), None);
    }

    #[test]
    fn old_registry_json_without_start_time_loads() {
        let dir = tmp_state_dir("legacy-json");
        fs::write(
            dir.join("procs.json"),
            format!(
                r#"{{"1234":{{"pid":1234,"command":"sleep 20","stdout_path":"{}","stderr_path":"{}","started_at":"2026-12-01T00:00:00+00:00"}}}}"#,
                std::env::temp_dir()
                    .join("pcms-legacy.out.txt")
                    .display(),
                std::env::temp_dir()
                    .join("pcms-legacy.err.txt")
                    .display()
            ),
        )
        .unwrap();
        let reg = ProcessRegistry::load(&dir);
        let e = reg.entries.get(&1234).expect("legacy entry loads");
        assert_eq!(e.start_time_ticks, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gc_drops_reused_pid_keeps_matching_and_legacy_live() {
        let dir = tmp_state_dir("gc-reused");
        let me = std::process::id();
        let my_ticks = process_start_time_ticks(me).expect("own start time readable");
        let mut reg = ProcessRegistry::load(&dir);
        // Wrong ticks for a live PID: reused -> dropped by GC, and
        // never reported as the same/running process.
        let mut wrong = entry(me);
        wrong.start_time_ticks = Some(my_ticks.wrapping_add(1));
        assert!(!entry_is_same_process(&wrong));
        assert!(!entry_is_running(&wrong));
        reg.insert(wrong);
        assert_eq!(reg.gc_dead(), vec![me]);
        assert!(reg.entries.is_empty());
        // Matching ticks: same process, kept.
        let mut right = entry(me);
        right.start_time_ticks = Some(my_ticks);
        assert!(entry_is_same_process(&right));
        assert!(entry_is_running(&right));
        reg.insert(right);
        assert!(reg.gc_dead().is_empty());
        // Legacy None with live PID: running for output, kept by GC,
        // but not identity-verified.
        reg.insert(entry(me));
        assert!(entry_is_running(&entry(me)));
        assert!(!entry_is_same_process(&entry(me)));
        assert!(reg.gc_dead().is_empty());
        let _ = fs::remove_dir_all(&dir);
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
