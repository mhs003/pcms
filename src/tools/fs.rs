//! `read_file` / `write_file` / `list_directory` (spec §5.2–§5.4), plus
//! `search_files` / `edit_file` / `file_stat` / `copy_file` /
//! `move_file` / `delete_file`. The mutating additions are files-only
//! (directories refused, except `delete_file` with `recursive=true`),
//! refuse to overwrite without `overwrite=true`, and go through the
//! same `[safety.paths]` + always-on protection as `write_file`.
//!
//! Order of checks is exactly the Python order: exists → size cap (before
//! any read/write) → read/write. Text is tried first; a decode failure
//! falls back to base64. `write_file` creates parent directories after
//! the size check and writes bytes verbatim (no newline translation).
//!
//! DECISIONS (spec §13 items 6, 7 — unpinned):
//! * Encodings: Python accepts any codec name; this port supports
//!   `utf-8` (and aliases), `ascii`, `latin-1`/`iso-8859-1`, and
//!   `utf-16`/`utf-16-le`/`utf-16-be`. Any other name fails with
//!   `LookupError: unknown encoding: <name>` — the same class Python
//!   raises (`LookupError`) for an unknown codec. `read_file` also
//!   accepts `encoding = "base64"` as an explicit request for base64
//!   output (the same shape as the binary fallback).
//! * Base64: Python's `b64decode` with defaults silently discards
//!   non-alphabet characters and then requires correct padding. This port
//!   filters to the alphabet first, then decodes strictly; a padding or
//!   alphabet error surfaces as `binascii.Error: Invalid padding`.
//! * `list_directory` `modified` is local time, ISO 8601, microseconds
//!   included only when nonzero (matching Python's `isoformat()`).

use crate::redact::Redactor;
use crate::server::AppState;
use crate::tools::{
    arg_bool, arg_bool_checked, arg_opt_str_checked, arg_str, err_dict, io_error_string, ok_dict,
    page, pagination, ToolResult,
};
use base64::Engine;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

enum DecodeFailure {
    /// Unknown codec name → `LookupError`.
    Lookup,
    /// Bytes are not valid in this codec → base64 fallback (read) or
    /// `UnicodeDecodeError` (write path never decodes).
    InvalidData,
}

fn normalise_encoding(encoding: &str) -> String {
    encoding.to_ascii_lowercase().replace(['-', '_'], "")
}

/// Decode bytes with a named codec. Only the codecs listed in the module
/// docs are supported.
fn decode_text(bytes: &[u8], encoding: &str) -> Result<String, DecodeFailure> {
    match normalise_encoding(encoding).as_str() {
        "utf8" | "u8" => String::from_utf8(bytes.to_vec()).map_err(|_| DecodeFailure::InvalidData),
        "ascii" | "usascii" => {
            if bytes.iter().all(|b| b.is_ascii()) {
                Ok(bytes.iter().map(|b| *b as char).collect())
            } else {
                Err(DecodeFailure::InvalidData)
            }
        }
        "latin1" | "iso88591" => Ok(bytes.iter().map(|b| *b as char).collect()),
        "utf16" | "utf16le" | "utf16be" => decode_utf16(bytes, encoding),
        _ => Err(DecodeFailure::Lookup),
    }
}

fn decode_utf16(bytes: &[u8], encoding: &str) -> Result<String, DecodeFailure> {
    let norm = normalise_encoding(encoding);
    let (le, mut start) = if norm == "utf16" {
        if bytes.starts_with(&[0xFF, 0xFE]) {
            (true, 2)
        } else if bytes.starts_with(&[0xFE, 0xFF]) {
            (false, 2)
        } else {
            (true, 0) // Python utf-16 without a BOM defaults to LE.
        }
    } else {
        (norm == "utf16le", 0)
    };
    if !(bytes.len() - start).is_multiple_of(2) {
        return Err(DecodeFailure::InvalidData);
    }
    let mut units = Vec::with_capacity((bytes.len() - start) / 2);
    while start < bytes.len() {
        let u = if le {
            u16::from_le_bytes([bytes[start], bytes[start + 1]])
        } else {
            u16::from_be_bytes([bytes[start], bytes[start + 1]])
        };
        units.push(u);
        start += 2;
    }
    String::from_utf16(&units).map_err(|_| DecodeFailure::InvalidData)
}

/// Encode text with a named codec (write path). Fails with `LookupError`
/// for an unknown codec, or a `UnicodeEncodeError`-style message for a
/// character the codec cannot represent.
fn encode_text(text: &str, encoding: &str) -> Result<Vec<u8>, String> {
    match normalise_encoding(encoding).as_str() {
        "utf8" | "u8" => Ok(text.as_bytes().to_vec()),
        "ascii" | "usascii" => {
            if let Some((pos, ch)) = text.char_indices().find(|(_, c)| !c.is_ascii()) {
                Err(format!(
                    "UnicodeEncodeError: 'ascii' codec can't encode character {ch:?} in position {pos}: ordinal not in range(128)"
                ))
            } else {
                Ok(text.as_bytes().to_vec())
            }
        }
        "latin1" | "iso88591" => {
            let mut out = Vec::with_capacity(text.len());
            for (pos, ch) in text.char_indices() {
                let cp = ch as u32;
                if cp > 0xFF {
                    return Err(format!(
                        "UnicodeEncodeError: 'latin-1' codec can't encode character {ch:?} in position {pos}: ordinal not in range(256)"
                    ));
                }
                out.push(cp as u8);
            }
            Ok(out)
        }
        "utf16" => {
            let mut out = vec![0xFF, 0xFE]; // BOM, LE.
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            Ok(out)
        }
        "utf16le" => {
            let mut out = Vec::new();
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            Ok(out)
        }
        "utf16be" => {
            let mut out = Vec::new();
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            Ok(out)
        }
        _ => Err(format!("LookupError: unknown encoding: {encoding}")),
    }
}

/// Python `base64.b64decode` with defaults: discard non-alphabet
/// characters, then require correct padding.
fn b64decode_non_validating(content: &str) -> Result<Vec<u8>, String> {
    let filtered: String = content
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=')
        .collect();
    // '=' may only appear as trailing padding (max 2), and the length
    // must be a multiple of 4 once padding is correct.
    if !filtered.len().is_multiple_of(4) {
        return Err("binascii.Error: Invalid padding".to_string());
    }
    base64::engine::general_purpose::STANDARD
        .decode(&filtered)
        .map_err(|_| "binascii.Error: Invalid padding".to_string())
}

/// Absolute path with symlinks resolved (Python `Path.resolve()`). Falls
/// back to a lexical absolute path if resolution fails.
fn resolved(path: &Path) -> String {
    match std::fs::canonicalize(path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => {
            if path.is_absolute() {
                path.to_string_lossy().into_owned()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path).to_string_lossy().into_owned())
                    .unwrap_or_else(|_| path.to_string_lossy().into_owned())
            }
        }
    }
}

/// Local-time ISO 8601, microseconds only when nonzero (Python
/// `datetime.fromtimestamp(...).isoformat()`).
fn mtime_iso(md: &std::fs::Metadata) -> String {
    let Ok(modified) = md.modified() else {
        return String::new();
    };
    let dt: chrono::DateTime<chrono::Local> =
        chrono::DateTime::<chrono::Utc>::from(modified).with_timezone(&chrono::Local);
    if dt.timestamp_subsec_nanos() == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        dt.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

/// Read at most `max` bytes from `reader`, streaming through a
/// `take(max + 1)` cap so an over-cap source is detected after reading
/// one byte past the cap, never by buffering the whole thing. Returns
/// `None` when the source holds more than `max` bytes.
fn read_capped<R: Read>(reader: R, max: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    reader.take(max.saturating_add(1)).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        Ok(None)
    } else {
        Ok(Some(buf))
    }
}

/// Render read bytes for the requested `encoding`: decoded text, an
/// explicit `encoding = "base64"` request (base64 output, same shape as
/// the binary fallback), the base64 fallback when the bytes are not
/// valid in the named codec, or `LookupError` for an unknown codec.
fn read_content_dict(bytes: &[u8], encoding: &str, redactor: &Redactor) -> ToolResult {
    let size = bytes.len() as u64;
    if normalise_encoding(encoding) == "base64" {
        return ok_dict(serde_json::json!({
            "content": base64::engine::general_purpose::STANDARD.encode(bytes),
            "encoding": "base64",
            "size": size,
        }));
    }
    match decode_text(bytes, encoding) {
        Ok(text) => ok_dict(serde_json::json!({
            "content": text,
            "encoding": encoding,
            "size": size,
        })),
        Err(DecodeFailure::Lookup) => {
            err_dict(redactor.safe_error("LookupError", &format!("unknown encoding: {encoding}")))
        }
        Err(DecodeFailure::InvalidData) => ok_dict(serde_json::json!({
            "content": base64::engine::general_purpose::STANDARD.encode(bytes),
            "encoding": "base64",
            "size": size,
        })),
    }
}

pub async fn read_file(args: &Value, state: &AppState) -> ToolResult {
    let path = arg_str(args, "path", "").to_string();
    if let Err(msg) =
        crate::safety::check_path(state, Path::new(&path), crate::safety::PathAccess::Read)
    {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let encoding = arg_str(args, "encoding", "utf-8").to_string();
    let max = state.config.max_read_bytes;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        // 1. Exists (symlinks followed; a broken symlink counts as not
        // existing — and so does a permission error on stat, as in Python's
        // Path.exists()).
        let md = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                return err_dict(redactor.sanitize(&format!("Not found: {path}")));
            }
        };
        // 2. Type check BEFORE opening: only regular files are read.
        // A directory keeps its IsADirectory error (the read attempt
        // below fails exactly as it did before); anything else that is
        // not a regular file (device, FIFO, socket, ...) is rejected
        // without opening it, so e.g. /dev/zero can never stream
        // forever and a FIFO can never block waiting for a writer.
        if md.is_dir() {
            return match std::fs::read(&path) {
                Err(e) => err_dict(io_error_string(&redactor, &e, Some(&path))),
                Ok(_) => err_dict(io_error_string(
                    &redactor,
                    &std::io::Error::from(std::io::ErrorKind::IsADirectory),
                    Some(&path),
                )),
            };
        }
        if !md.is_file() {
            return err_dict(redactor.sanitize(&format!("Not a regular file: {path}")));
        }
        // 3. Early size reject from stat, before reading. (A file that
        // grows after this, or whose stat size understates its content
        // like /proc files, is still bounded by the capped read below.)
        let size = md.len();
        if size > max {
            return err_dict(format!("File too large ({size} bytes, max {max})"));
        }
        // 4. Streamed capped read; the reported size is the number of
        // bytes actually read, not the stat size.
        let file = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(e) => return err_dict(io_error_string(&redactor, &e, Some(&path))),
        };
        let bytes = match read_capped(file, max) {
            Ok(Some(b)) => b,
            Ok(None) => {
                return err_dict(format!("File too large (>{max} bytes, max {max})"));
            }
            Err(e) => return err_dict(io_error_string(&redactor, &e, Some(&path))),
        };
        read_content_dict(&bytes, &encoding, &redactor)
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("read_file failed: {e}")))?;
    out
}

pub async fn write_file(args: &Value, state: &AppState) -> ToolResult {
    let path = arg_str(args, "path", "").to_string();
    let content = arg_str(args, "content", "").to_string();
    let encoding = arg_str(args, "encoding", "utf-8").to_string();
    let base64_encoded = arg_bool(args, "base64_encoded", false);
    let max = state.config.max_write_bytes;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let config = state.config.clone();
    let out = tokio::task::spawn_blocking(move || {
        // Size check happens on the encoded bytes, BEFORE any write.
        let data: Vec<u8> = if base64_encoded {
            match b64decode_non_validating(&content) {
                Ok(d) => d,
                Err(msg) => return err_dict(redactor.sanitize(&msg)),
            }
        } else {
            match encode_text(&content, &encoding) {
                Ok(d) => d,
                Err(msg) => {
                    // The message already carries its class prefix
                    // (LookupError / UnicodeEncodeError); sanitise only.
                    return err_dict(redactor.sanitize(&msg));
                }
            }
        };
        if data.len() as u64 > max {
            return err_dict(format!(
                "Content too large ({} bytes, max {max})",
                data.len()
            ));
        }
        let p = PathBuf::from(&path);
        // Path policy + self-protection: never overwrite pcms
        // config/state/binary or denied/outside-allow roots.
        if let Err(msg) =
            crate::safety::check_path_config(&config, &p, crate::safety::PathAccess::Write)
        {
            return err_dict(redactor.sanitize(&msg));
        }
        // Parent directories are created AFTER the size check.
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return err_dict(io_error_string(
                        &redactor,
                        &e,
                        Some(&parent.to_string_lossy()),
                    ));
                }
            }
        }
        if let Err(e) = std::fs::write(&p, &data) {
            return err_dict(io_error_string(&redactor, &e, Some(&path)));
        }
        let size = std::fs::metadata(&p)
            .map(|m| m.len())
            .unwrap_or(data.len() as u64);
        ok_dict(serde_json::json!({
            "success": true,
            "path": resolved(&p),
            "size": size,
        }))
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("write_file failed: {e}")))?;
    out
}

/// Collect directory entries under the caps: at most `max_entries`
/// entries, recursing at most `max_depth` deep (root entries are
/// depth 1; non-recursive is depth 1 only). Returns the paths plus
/// `truncated`: true when collection stopped at the entry cap, or a
/// subdirectory sat at the depth cap and was not descended into.
/// Python rglob("*") yields files AND directories at all depths,
/// flattened, sorted by path (sorting happens in the caller). A
/// permission error listing a subdirectory fails the whole call
/// (only per-entry stat PermissionErrors are skipped — see
/// list_directory).
fn collect_entries(
    root: &Path,
    recursive: bool,
    max_entries: usize,
    max_depth: usize,
    redactor: &Redactor,
) -> Result<(Vec<PathBuf>, bool), String> {
    let depth_cap = if recursive { max_depth } else { 1 };
    let mut out: Vec<PathBuf> = Vec::new();
    let mut truncated = false;
    if depth_cap == 0 {
        // Nothing may be listed; truncated iff anything exists.
        let mut rd = std::fs::read_dir(root)
            .map_err(|e| io_error_string(redactor, &e, Some(&root.to_string_lossy())))?;
        return Ok((out, rd.next().is_some()));
    }
    // Stack of (directory, depth of the entries inside it).
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 1)];
    'outer: while let Some((dir, depth)) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                return Err(io_error_string(redactor, &e, Some(&dir.to_string_lossy())));
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    return Err(io_error_string(redactor, &e, None));
                }
            };
            if out.len() >= max_entries {
                truncated = true;
                break 'outer;
            }
            let p = entry.path();
            // Descend only into real directories, never into symlinked
            // ones: Python's rglob() does not follow symlinked dirs by
            // default, and following them could loop forever.
            if recursive && entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                if depth < depth_cap {
                    stack.push((p.clone(), depth + 1));
                } else {
                    truncated = true;
                }
            }
            out.push(p);
        }
    }
    Ok((out, truncated))
}

pub async fn list_directory(args: &Value, state: &AppState) -> ToolResult {
    let path = arg_str(args, "path", "").to_string();
    if let Err(msg) =
        crate::safety::check_path(state, Path::new(&path), crate::safety::PathAccess::Read)
    {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let recursive = match arg_bool_checked(args, "recursive", false) {
        Ok(v) => v,
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };
    let (offset, limit) = match pagination(args, None, None) {
        Ok(v) => v,
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };
    let max_entries = state.config.max_list_entries;
    let max_depth = state.config.max_list_depth;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        // Checks, in order: exists, then is-a-directory.
        let md = match std::fs::metadata(&p) {
            Ok(m) => m,
            Err(_) => {
                return err_dict(redactor.sanitize(&format!("Not found: {path}")));
            }
        };
        if !md.is_dir() {
            return err_dict(redactor.sanitize(&format!("Not a directory: {path}")));
        }
        let (mut items, truncated) =
            match collect_entries(&p, recursive, max_entries, max_depth, &redactor) {
                Ok(v) => v,
                Err(msg) => return err_dict(msg),
            };
        // Sorted by path (Python sorts the Path objects = their strings).
        items.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
        let mut entries = Vec::with_capacity(items.len());
        for item in &items {
            // Per-entry stat: PermissionError skips the entry silently;
            // any other error (e.g. a broken symlink's stat raising
            // FileNotFoundError) fails the whole call.
            let st = match std::fs::metadata(item) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => continue,
                Err(e) => {
                    return err_dict(io_error_string(
                        &redactor,
                        &e,
                        Some(&item.to_string_lossy()),
                    ));
                }
            };
            let is_dir = st.is_dir();
            let is_file = st.is_file();
            entries.push(serde_json::json!({
                "name": item.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                "path": item.to_string_lossy(),
                "type": if is_dir { "dir" } else { "file" },
                "size": if is_file { Some(st.len()) } else { None },
                "modified": mtime_iso(&st),
            }));
        }
        // Pagination over the collected (capped, sorted) entries:
        // `total` is what was collected, `truncated` says the caps
        // stopped collection, so paging cannot go past the cap.
        let total = entries.len();
        let (entries, next_offset) = page(entries, offset, limit);
        ok_dict(serde_json::json!({
            "path": resolved(&p),
            "count": entries.len(),
            "total": total,
            "entries": entries,
            "truncated": truncated,
            "next_offset": next_offset,
        }))
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("list_directory failed: {e}")))?;
    out
}

/// Per-file content-search cap: files larger than this (or than
/// `max_read_bytes`, if smaller) are skipped for content matching.
const SEARCH_CONTENT_MAX_BYTES: u64 = 1024 * 1024;
/// Total bytes read across one `search_files` content scan.
const SEARCH_CONTENT_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

pub async fn search_files(args: &Value, state: &AppState) -> ToolResult {
    let path = arg_str(args, "path", "").to_string();
    let pattern = arg_str(args, "pattern", "").to_string();
    let content = match arg_opt_str_checked(args, "content") {
        Ok(v) => v.map(|s| s.to_string()),
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };
    if pattern.is_empty() && content.as_deref().unwrap_or("").is_empty() {
        return err_dict(
            "ValueError: pattern must be non-empty unless content is given".to_string(),
        );
    }
    if let Err(msg) =
        crate::safety::check_path(state, Path::new(&path), crate::safety::PathAccess::Read)
    {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let (offset, limit) = match pagination(args, Some(100), Some(1000)) {
        Ok(v) => v,
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };
    let max_entries = state.config.max_list_entries;
    let max_depth = state.config.max_list_depth;
    let content_cap = state.config.max_read_bytes.min(SEARCH_CONTENT_MAX_BYTES);
    let config = state.config.clone();
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        let md = match std::fs::metadata(&p) {
            Ok(m) => m,
            Err(_) => return err_dict(redactor.sanitize(&format!("Not found: {path}"))),
        };
        if !md.is_dir() {
            return err_dict(redactor.sanitize(&format!("Not a directory: {path}")));
        }
        let (mut items, mut truncated) =
            match collect_entries(&p, true, max_entries, max_depth, &redactor) {
                Ok(v) => v,
                Err(msg) => return err_dict(msg),
            };
        items.sort_by(|a, b| a.to_string_lossy().cmp(&b.to_string_lossy()));
        let mut matches: Vec<Value> = Vec::new();
        let mut scanned_bytes: u64 = 0;
        for item in &items {
            let name = item
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !pattern.is_empty() && !name.contains(&pattern) {
                continue;
            }
            let st = match std::fs::metadata(item) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let mut matched: Vec<&str> = Vec::new();
            if !pattern.is_empty() {
                matched.push("name");
            }
            if let Some(needle) = &content {
                // Content is read only from regular files that pass
                // the read path policy themselves (a symlink inside
                // the tree must not leak a protected target).
                if !st.is_file() || st.len() > content_cap {
                    continue;
                }
                if crate::safety::check_path_config(&config, item, crate::safety::PathAccess::Read)
                    .is_err()
                {
                    continue;
                }
                if scanned_bytes.saturating_add(st.len()) > SEARCH_CONTENT_TOTAL_BYTES {
                    truncated = true;
                    break;
                }
                scanned_bytes = scanned_bytes.saturating_add(st.len());
                let bytes = match std::fs::read(item) {
                    Ok(b) => b,
                    Err(_) => continue,
                };
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };
                if !text.contains(needle.as_str()) {
                    continue;
                }
                matched.push("content");
            }
            matches.push(serde_json::json!({
                "name": name,
                "path": item.to_string_lossy(),
                "type": if st.is_dir() { "dir" } else { "file" },
                "size": if st.is_file() { Some(st.len()) } else { None },
                "modified": mtime_iso(&st),
                "matched": matched,
            }));
        }
        let total = matches.len();
        let (entries, next_offset) = page(matches, offset, limit);
        ok_dict(serde_json::json!({
            "path": resolved(&p),
            "count": entries.len(),
            "total": total,
            "entries": entries,
            "truncated": truncated,
            "next_offset": next_offset,
        }))
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("search_files failed: {e}")))?;
    out
}

/// Write `data` to `path` atomically: a `create_new` temp file in the
/// same directory, then rename over the target. The temp file is
/// removed on any failure. Unix permissions of an existing target
/// are preserved when `preserve_mode_of` is given.
fn atomic_write(path: &Path, data: &[u8], preserve_mode_of: Option<&Path>) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let mut tmp: Option<PathBuf> = None;
    let mut file: Option<std::fs::File> = None;
    for attempt in 0..16 {
        let candidate = parent.join(format!(
            ".pcms-tmp-{}-{}-{attempt}",
            std::process::id(),
            rand::random::<u32>()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                tmp = Some(candidate);
                file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (tmp, mut file) = match (tmp, file) {
        (Some(t), Some(f)) => (t, f),
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not create a temp file",
            ))
        }
    };
    let result = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        if let Some(src) = preserve_mode_of {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(md) = std::fs::metadata(src) {
                let _ = std::fs::set_permissions(
                    &tmp,
                    std::fs::Permissions::from_mode(md.permissions().mode()),
                );
            }
        }
        #[cfg(not(unix))]
        let _ = preserve_mode_of;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub async fn edit_file(args: &Value, state: &AppState) -> ToolResult {
    let path = arg_str(args, "path", "").to_string();
    let old_text = arg_str(args, "old_text", "").to_string();
    let new_text = arg_str(args, "new_text", "").to_string();
    if old_text.is_empty() {
        return err_dict("ValueError: old_text must be non-empty".to_string());
    }
    if let Err(msg) =
        crate::safety::check_path(state, Path::new(&path), crate::safety::PathAccess::Write)
    {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let max_read = state.config.max_read_bytes;
    let max_write = state.config.max_write_bytes;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        let md = match std::fs::metadata(&p) {
            Ok(m) => m,
            Err(_) => return err_dict(redactor.sanitize(&format!("Not found: {path}"))),
        };
        if !md.is_file() {
            return err_dict(redactor.sanitize(&format!("Not a regular file: {path}")));
        }
        if md.len() > max_read {
            return err_dict(format!(
                "File too large ({} bytes, max {max_read})",
                md.len()
            ));
        }
        let bytes = match std::fs::read(&p) {
            Ok(b) => b,
            Err(e) => return err_dict(io_error_string(&redactor, &e, Some(&path))),
        };
        let text = match String::from_utf8(bytes) {
            Ok(t) => t,
            Err(_) => {
                return err_dict(redactor.sanitize(&format!("Not a UTF-8 text file: {path}")))
            }
        };
        let occurrences = text.matches(old_text.as_str()).count();
        if occurrences == 0 {
            return err_dict("old_text not found (0 matches); file unchanged".to_string());
        }
        if occurrences > 1 {
            return err_dict(format!(
                "old_text matches {occurrences} times; refusing ambiguous edit, file unchanged"
            ));
        }
        let edited = text.replacen(old_text.as_str(), new_text.as_str(), 1);
        if edited.len() as u64 > max_write {
            return err_dict(format!(
                "Edited content too large ({} bytes, max {max_write})",
                edited.len()
            ));
        }
        if let Err(e) = atomic_write(&p, edited.as_bytes(), Some(&p)) {
            return err_dict(io_error_string(&redactor, &e, Some(&path)));
        }
        ok_dict(serde_json::json!({
            "success": true,
            "path": resolved(&p),
            "size": edited.len(),
            "replacements": 1,
        }))
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("edit_file failed: {e}")))?;
    out
}

/// ISO-8601 local time for an optional `SystemTime`.
fn time_iso(t: std::io::Result<std::time::SystemTime>) -> Option<String> {
    let t = t.ok()?;
    let dt: chrono::DateTime<chrono::Local> =
        chrono::DateTime::<chrono::Utc>::from(t).with_timezone(&chrono::Local);
    Some(if dt.timestamp_subsec_nanos() == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        dt.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    })
}

pub async fn file_stat(args: &Value, state: &AppState) -> ToolResult {
    let path = arg_str(args, "path", "").to_string();
    if let Err(msg) =
        crate::safety::check_path(state, Path::new(&path), crate::safety::PathAccess::Read)
    {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        // symlink_metadata: the link itself is statted, never
        // followed, so non-regular files and broken links report
        // metadata instead of errors.
        let md = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => return err_dict(redactor.sanitize(&format!("Not found: {path}"))),
        };
        let ft = md.file_type();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(md.permissions().mode())
        };
        #[cfg(not(unix))]
        let mode: Option<u32> = None;
        ok_dict(serde_json::json!({
            "path": resolved(&p),
            "size": md.len(),
            "modified": time_iso(md.modified()),
            "created": time_iso(md.created()),
            "accessed": time_iso(md.accessed()),
            "is_dir": ft.is_dir(),
            "is_file": ft.is_file(),
            "is_symlink": ft.is_symlink(),
            "readonly": md.permissions().readonly(),
            "mode": mode,
        }))
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("file_stat failed: {e}")))?;
    out
}

/// Shared copy/move argument + guard validation. Returns an error
/// dict result on failure.
fn copy_move_args(args: &Value, state: &AppState) -> Result<(String, String, bool), ToolResult> {
    let src = arg_str(args, "src", "").to_string();
    let dst = arg_str(args, "dst", "").to_string();
    let overwrite = match arg_bool_checked(args, "overwrite", false) {
        Ok(v) => v,
        Err(msg) => return Err(err_dict(state.redactor.sanitize(&msg))),
    };
    if src.is_empty() || dst.is_empty() {
        return Err(err_dict(
            "ValueError: src and dst must be non-empty".to_string(),
        ));
    }
    if let Err(msg) =
        crate::safety::check_path(state, Path::new(&src), crate::safety::PathAccess::Read)
    {
        return Err(err_dict(state.redactor.sanitize(&msg)));
    }
    if let Err(msg) =
        crate::safety::check_path(state, Path::new(&dst), crate::safety::PathAccess::Write)
    {
        return Err(err_dict(state.redactor.sanitize(&msg)));
    }
    Ok((src, dst, overwrite))
}

/// Validate the source of a copy/move: exists, regular file (v1 is
/// files-only), and not the same file as the destination.
fn validate_copy_source(
    src: &Path,
    dst: &Path,
    redactor: &Redactor,
) -> Result<std::fs::Metadata, ToolResult> {
    let md = match std::fs::metadata(src) {
        Ok(m) => m,
        Err(_) => {
            return Err(err_dict(
                redactor.sanitize(&format!("Not found: {}", src.display())),
            ))
        }
    };
    if md.is_dir() {
        return Err(err_dict(redactor.sanitize(&format!(
            "Is a directory (only regular files are supported): {}",
            src.display()
        ))));
    }
    if !md.is_file() {
        return Err(err_dict(
            redactor.sanitize(&format!("Not a regular file: {}", src.display())),
        ));
    }
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(src), std::fs::canonicalize(dst)) {
        if a == b {
            return Err(err_dict(
                "ValueError: src and dst are the same file".to_string(),
            ));
        }
    }
    Ok(md)
}

/// Validate the destination of a copy/move: no overwrite without the
/// flag, never a directory; parent directories are created.
fn validate_copy_dest(dst: &Path, overwrite: bool, redactor: &Redactor) -> Result<(), ToolResult> {
    if let Ok(md) = std::fs::symlink_metadata(dst) {
        if md.is_dir() {
            return Err(err_dict(redactor.sanitize(&format!(
                "Destination is a directory: {}",
                dst.display()
            ))));
        }
        if !overwrite {
            return Err(err_dict(redactor.sanitize(&format!(
                "Destination already exists (pass overwrite=true to replace it): {}",
                dst.display()
            ))));
        }
    }
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return Err(err_dict(io_error_string(
                    redactor,
                    &e,
                    Some(&parent.to_string_lossy()),
                )));
            }
        }
    }
    Ok(())
}

/// Stream-copy `src` to `dst` via a temp file + rename, capped at
/// `max_bytes` (detected one byte past the cap, never buffered).
fn copy_file_capped(src: &Path, dst: &Path, max_bytes: u64) -> Result<u64, std::io::Error> {
    let mut input = std::fs::File::open(src)?;
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let tmp = parent.join(format!(
        ".pcms-tmp-{}-{}",
        std::process::id(),
        rand::random::<u32>()
    ));
    let result = (|| -> Result<u64, std::io::Error> {
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let copied = std::io::copy(
            &mut std::io::Read::by_ref(&mut input).take(max_bytes.saturating_add(1)),
            &mut output,
        )?;
        if copied > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                format!("file too large (>{max_bytes} bytes, max {max_bytes})"),
            ));
        }
        output.sync_all()?;
        drop(output);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(md) = std::fs::metadata(src) {
                let _ = std::fs::set_permissions(
                    &tmp,
                    std::fs::Permissions::from_mode(md.permissions().mode()),
                );
            }
        }
        std::fs::rename(&tmp, dst)?;
        Ok(copied)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub async fn copy_file(args: &Value, state: &AppState) -> ToolResult {
    let (src, dst, overwrite) = match copy_move_args(args, state) {
        Ok(v) => v,
        Err(result) => return result,
    };
    let max_write = state.config.max_write_bytes;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        let src_p = PathBuf::from(&src);
        let dst_p = PathBuf::from(&dst);
        let md = match validate_copy_source(&src_p, &dst_p, &redactor) {
            Ok(m) => m,
            Err(result) => return result,
        };
        if md.len() > max_write {
            return err_dict(format!(
                "File too large ({} bytes, max {max_write})",
                md.len()
            ));
        }
        if let Err(result) = validate_copy_dest(&dst_p, overwrite, &redactor) {
            return result;
        }
        match copy_file_capped(&src_p, &dst_p, max_write) {
            Ok(size) => ok_dict(serde_json::json!({
                "success": true,
                "src": resolved(&src_p),
                "dst": resolved(&dst_p),
                "size": size,
            })),
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => err_dict(e.to_string()),
            Err(e) => err_dict(io_error_string(&redactor, &e, Some(&dst))),
        }
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("copy_file failed: {e}")))?;
    out
}

pub async fn move_file(args: &Value, state: &AppState) -> ToolResult {
    let (src, dst, overwrite) = match copy_move_args(args, state) {
        Ok(v) => v,
        Err(result) => return result,
    };
    let max_write = state.config.max_write_bytes;
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        let src_p = PathBuf::from(&src);
        let dst_p = PathBuf::from(&dst);
        let md = match validate_copy_source(&src_p, &dst_p, &redactor) {
            Ok(m) => m,
            Err(result) => return result,
        };
        if let Err(result) = validate_copy_dest(&dst_p, overwrite, &redactor) {
            return result;
        }
        match std::fs::rename(&src_p, &dst_p) {
            Ok(()) => ok_dict(serde_json::json!({
                "success": true,
                "src": resolved(&src_p),
                "dst": resolved(&dst_p),
                "size": md.len(),
            })),
            Err(e)
                if matches!(e.raw_os_error(), Some(18) | Some(17))
                    || e.kind() == std::io::ErrorKind::CrossesDevices =>
            {
                // Cross-filesystem: copy (capped) then delete the
                // source only after the copy lands.
                if md.len() > max_write {
                    return err_dict(format!(
                        "File too large for cross-filesystem move ({} bytes, max {max_write})",
                        md.len()
                    ));
                }
                match copy_file_capped(&src_p, &dst_p, max_write) {
                    Ok(size) => match std::fs::remove_file(&src_p) {
                        Ok(()) => ok_dict(serde_json::json!({
                            "success": true,
                            "src": resolved(&src_p),
                            "dst": resolved(&dst_p),
                            "size": size,
                        })),
                        Err(e) => err_dict(io_error_string(&redactor, &e, Some(&src))),
                    },
                    Err(e) => err_dict(io_error_string(&redactor, &e, Some(&dst))),
                }
            }
            Err(e) => err_dict(io_error_string(&redactor, &e, Some(&dst))),
        }
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("move_file failed: {e}")))?;
    out
}

pub async fn delete_file(args: &Value, state: &AppState) -> ToolResult {
    let path = arg_str(args, "path", "").to_string();
    let recursive = match arg_bool_checked(args, "recursive", false) {
        Ok(v) => v,
        Err(msg) => return err_dict(state.redactor.sanitize(&msg)),
    };
    if path.is_empty() {
        return err_dict("ValueError: path must be non-empty".to_string());
    }
    // Always-on write protection (config/state dirs, ~/.ssh,
    // ~/.gnupg, the binary) plus [safety.paths] roots.
    if let Err(msg) =
        crate::safety::check_path(state, Path::new(&path), crate::safety::PathAccess::Write)
    {
        return err_dict(state.redactor.sanitize(&msg));
    }
    let config = state.config.clone();
    let redactor: Arc<Redactor> = state.redactor.clone();
    let out = tokio::task::spawn_blocking(move || {
        let p = PathBuf::from(&path);
        let md = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => return err_dict(redactor.sanitize(&format!("Not found: {path}"))),
        };
        // Extra always-on refusals beyond check_path: the home
        // directory itself, the filesystem root, and the server's
        // working directory can never be deleted through this tool.
        let target = std::fs::canonicalize(&p).unwrap_or_else(|_| {
            if p.is_absolute() {
                p.clone()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&p))
                    .unwrap_or_else(|_| p.clone())
            }
        });
        let home =
            std::fs::canonicalize(&config.home_dir).unwrap_or_else(|_| config.home_dir.clone());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        if target == home
            || target.parent().is_none()
            || target == cwd
            || target == config.config_dir
            || target == config.state_dir
        {
            return err_dict(
                redactor.sanitize(&format!("Refusing to delete protected path: {path}")),
            );
        }
        let ft = md.file_type();
        let deleted = if ft.is_symlink() {
            // Delete the link itself, never its target.
            #[cfg(windows)]
            let result = if std::fs::metadata(&p).map(|m| m.is_dir()).unwrap_or(false) {
                std::fs::remove_dir(&p)
            } else {
                std::fs::remove_file(&p)
            };
            #[cfg(not(windows))]
            let result = std::fs::remove_file(&p);
            match result {
                Ok(()) => "symlink",
                Err(e) => return err_dict(io_error_string(&redactor, &e, Some(&path))),
            }
        } else if ft.is_dir() {
            if !recursive {
                return err_dict(redactor.sanitize(&format!(
                    "Is a directory (pass recursive=true to delete it): {path}"
                )));
            }
            match std::fs::remove_dir_all(&p) {
                Ok(()) => "dir",
                Err(e) => return err_dict(io_error_string(&redactor, &e, Some(&path))),
            }
        } else {
            match std::fs::remove_file(&p) {
                Ok(()) => "file",
                Err(e) => return err_dict(io_error_string(&redactor, &e, Some(&path))),
            }
        };
        ok_dict(serde_json::json!({
            "success": true,
            "path": target.to_string_lossy(),
            "deleted": deleted,
        }))
    })
    .await
    .map_err(|e| crate::tools::ToolError(format!("delete_file failed: {e}")))?;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list_tree(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pcms-list-test-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b/c")).unwrap();
        for f in [
            "f1.txt",
            "f2.txt",
            "f3.txt",
            "a/af.txt",
            "a/b/bf.txt",
            "a/b/c/cf.txt",
        ] {
            std::fs::write(dir.join(f), "x").unwrap();
        }
        dir
    }

    #[test]
    fn collect_entries_caps() {
        let redactor = Redactor::new("/home/test", "/srv", "");
        let dir = list_tree("caps");
        // Generous caps: everything, not truncated.
        let (all, trunc) = collect_entries(&dir, true, 10000, 32, &redactor).unwrap();
        assert_eq!(all.len(), 9); // 3 files + a, af, b, bf, c, cf
        assert!(!trunc);
        // Entry cap stops collection and flags truncation.
        let (some, trunc) = collect_entries(&dir, true, 4, 32, &redactor).unwrap();
        assert_eq!(some.len(), 4);
        assert!(trunc);
        // Non-recursive entry cap.
        let (some, trunc) = collect_entries(&dir, false, 2, 32, &redactor).unwrap();
        assert_eq!(some.len(), 2);
        assert!(trunc);
        // Depth cap 1 recursive == non-recursive contents, but the
        // un-descended subdir flags truncation.
        let (shallow, trunc) = collect_entries(&dir, true, 10000, 1, &redactor).unwrap();
        assert_eq!(shallow.len(), 4); // f1 f2 f3 a
        assert!(trunc);
        // Depth 2 reaches a/af.txt and a/b but not deeper.
        let (mid, trunc) = collect_entries(&dir, true, 10000, 2, &redactor).unwrap();
        assert_eq!(mid.len(), 6);
        assert!(trunc);
        // Depth 0 lists nothing, truncated because entries exist.
        let (none, trunc) = collect_entries(&dir, true, 10000, 0, &redactor).unwrap();
        assert!(none.is_empty());
        assert!(trunc);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_explicit_base64_encoding_roundtrips() {
        let redactor = Redactor::new("/home/test", "/srv", "");
        let bytes: [u8; 8] = [0, 1, 2, 255, 254, 65, 0, 66];
        for encoding in ["base64", "Base64", "base-64"] {
            let out = read_content_dict(&bytes, encoding, &redactor).unwrap();
            let crate::tools::ToolOutcome::Dict(dict) = out else {
                panic!("expected dict outcome");
            };
            assert_eq!(dict["encoding"], "base64", "{encoding}");
            assert_eq!(dict["size"], 8, "{encoding}");
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(dict["content"].as_str().unwrap())
                .unwrap();
            assert_eq!(decoded, bytes, "{encoding}");
        }
        // Text bytes requested as base64 come back base64, not text.
        let out = read_content_dict(b"hello", "base64", &redactor).unwrap();
        let crate::tools::ToolOutcome::Dict(dict) = out else {
            panic!("expected dict outcome");
        };
        assert_eq!(dict["content"], "aGVsbG8=");
        // Unknown codecs still fail with LookupError.
        let out = read_content_dict(b"hello", "no-such-codec", &redactor).unwrap();
        let crate::tools::ToolOutcome::Dict(dict) = out else {
            panic!("expected dict outcome");
        };
        assert!(
            dict["error"].as_str().unwrap().contains("LookupError"),
            "{dict}"
        );
    }

    #[test]
    fn read_capped_under_at_and_over_cap() {
        assert_eq!(
            read_capped(std::io::Cursor::new(b"abc".to_vec()), 10).unwrap(),
            Some(b"abc".to_vec())
        );
        assert_eq!(
            read_capped(std::io::Cursor::new(b"abc".to_vec()), 3).unwrap(),
            Some(b"abc".to_vec())
        );
        assert_eq!(
            read_capped(std::io::Cursor::new(b"abcd".to_vec()), 3).unwrap(),
            None
        );
        assert_eq!(
            read_capped(std::io::Cursor::new(Vec::new()), 0).unwrap(),
            Some(Vec::new())
        );
        assert_eq!(
            read_capped(std::io::Cursor::new(b"x".to_vec()), 0).unwrap(),
            None
        );
    }
}
