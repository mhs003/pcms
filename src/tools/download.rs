//! `download_file` (spec §5.9).
//!
//! Parent directories are created **before** the request; the destination
//! file is opened (truncating) only after a successful status. The body
//! streams in 8 KiB chunks with a running byte count; the over-cap chunk
//! is never written and the partial file is **deleted** on the cap path
//! only — any other mid-download failure leaves the partial file on disk
//! (spec §5.9, §13 item 8). No `Authorization` header (or any credential)
//! is ever sent to the target. Client timeout 600 s; up to 20 redirects
//! (the httpx default — reqwest's own default is 10).
//!
//! Error-class note: httpx raises `HTTPStatusError` for error statuses
//! and `RequestError` subclasses for transport failures; reqwest reports
//! both as `reqwest::Error`, so this port constructs the same class names
//! around reqwest's messages.

use crate::server::AppState;
use crate::tools::{arg_str, err_dict, io_error_string, ok_dict, ToolResult};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

const CHUNK: usize = 8192;

pub async fn run(args: &Value, state: &AppState) -> ToolResult {
    let url = arg_str(args, "url", "").to_string();
    let destination = arg_str(args, "destination", "").to_string();
    let max = state.config.max_download_bytes;
    let redactor: Arc<crate::redact::Redactor> = state.redactor.clone();

    let dest = PathBuf::from(&destination);
    // 1. Parent directories first, before the request.
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = tokio::fs::create_dir_all(parent).await {
                return err_dict(io_error_string(
                    &redactor,
                    &e,
                    Some(&parent.to_string_lossy()),
                ));
            }
        }
    }
    // 2. GET with redirects followed, 600 s timeout, no custom headers.
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::limited(20))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return err_dict(redactor.safe_error("RequestError", &e.to_string()));
        }
    };
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            return err_dict(redactor.safe_error("RequestError", &e.to_string()));
        }
    };
    // 3. HTTP error status → fail; the destination file is NOT created.
    let status = resp.status();
    if status.is_client_error() || status.is_server_error() {
        let kind = if status.is_client_error() {
            "Client error"
        } else {
            "Server error"
        };
        return err_dict(redactor.safe_error(
            "HTTPStatusError",
            &format!("{kind} '{status}' for url '{url}'"),
        ));
    }
    // 4. Stream in 8 KiB chunks, appending to the destination (opened
    // "wb" — truncating any existing file at this point).
    let mut file = match tokio::fs::File::create(&dest).await {
        Ok(f) => f,
        Err(e) => return err_dict(io_error_string(&redactor, &e, Some(&destination))),
    };
    let mut downloaded: u64 = 0;
    let mut resp = resp;
    use tokio::io::AsyncWriteExt;
    while let Some(item) = resp.chunk().await.transpose() {
        let bytes = match item {
            Ok(b) => b,
            Err(e) => {
                // Non-cap failure: the partial file is left on disk.
                return err_dict(redactor.safe_error("RequestError", &e.to_string()));
            }
        };
        for piece in bytes.chunks(CHUNK) {
            downloaded += piece.len() as u64;
            if downloaded > max {
                // Over-cap chunk is never written; close and DELETE the
                // partial file.
                drop(file);
                let _ = tokio::fs::remove_file(&dest).await;
                return err_dict(format!("Download exceeded {max} bytes; aborted"));
            }
            if let Err(e) = file.write_all(piece).await {
                return err_dict(io_error_string(&redactor, &e, Some(&destination)));
            }
        }
    }
    if let Err(e) = file.flush().await {
        return err_dict(io_error_string(&redactor, &e, Some(&destination)));
    }
    drop(file);
    let size = tokio::fs::metadata(&dest)
        .await
        .map(|m| m.len())
        .unwrap_or(downloaded);
    let resolved = tokio::fs::canonicalize(&dest)
        .await
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| destination.clone());
    ok_dict(serde_json::json!({
        "success": true,
        "path": resolved,
        "size": size,
    }))
}
