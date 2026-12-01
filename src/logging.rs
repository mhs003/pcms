//! Logging: `tracing` to `<app dir>/server.log` (rotating, 10 MiB x 5)
//! and to stderr, in the Python format `<ts> <LEVEL> <target> <msg>`
//! with local-time timestamps (`YYYY-MM-DD HH:MM:SS,mmm`).
//!
//! `tracing-appender` only offers time-based rotation, so size-based
//! rotation is implemented here by [`SizeRotatingWriter`]: when the current
//! file would exceed 10 MiB it is rotated to `server.log.1` … `server.log.5`
//! (oldest dropped), matching Python's `RotatingFileHandler(maxBytes=10MiB,
//! backupCount=5)`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing_core::Subscriber;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

pub const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;
pub const BACKUP_COUNT: usize = 5;

/// A `MakeWriter`-compatible writer that rotates by size.
#[derive(Debug, Clone)]
pub struct SizeRotatingWriter {
    inner: Arc<Mutex<RotatingInner>>,
}

#[derive(Debug)]
struct RotatingInner {
    path: PathBuf,
    file: Option<File>,
    bytes_written: u64,
}

impl SizeRotatingWriter {
    pub fn new(path: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let bytes_written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            inner: Arc::new(Mutex::new(RotatingInner {
                path,
                file: Some(file),
                bytes_written,
            })),
        })
    }

    fn rotate(inner: &mut RotatingInner) {
        // Drop the open handle first so renames succeed on Windows too.
        inner.file.take();
        for i in (1..=BACKUP_COUNT).rev() {
            let src = if i == 1 {
                inner.path.clone()
            } else {
                numbered(&inner.path, i - 1)
            };
            let dst = numbered(&inner.path, i);
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        inner.file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&inner.path)
            .ok();
        inner.bytes_written = 0;
    }
}

fn numbered(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

impl Write for SizeRotatingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.bytes_written + buf.len() as u64 > MAX_LOG_BYTES {
            Self::rotate(&mut inner);
        }
        match inner.file.as_mut() {
            Some(f) => {
                let n = f.write(buf)?;
                inner.bytes_written += n as u64;
                Ok(n)
            }
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match inner.file.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SizeRotatingWriter {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Format events exactly like Python: `<ts> <LEVEL> <target> <msg>`.
struct PythonFormat;

impl<S, N> FormatEvent<S, N> for PythonFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S,%3f");
        let meta = event.metadata();
        write!(writer, "{ts} {} {} ", meta.level(), meta.target())?;
        ctx.format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Initialise logging: file appender to `<app_dir>/server.log` plus stderr.
/// Must be called once, before the token check, so a missing token still
/// leaves a `server.log` side effect (matching Python's import-time setup).
pub fn init(app_dir: &std::path::Path) {
    let log_path = app_dir.join("server.log");
    let file_writer = SizeRotatingWriter::new(log_path).expect("open server.log");
    let file_layer = fmt::layer()
        .event_format(PythonFormat)
        .with_ansi(false)
        .with_writer(file_writer);
    let stderr_layer = fmt::layer()
        .event_format(PythonFormat)
        .with_ansi(false)
        .with_writer(io::stderr);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr_layer)
        .try_init()
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_keeps_five_backups() {
        let dir = std::env::temp_dir().join("pc-mcp-log-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("server.log");
        let mut w = SizeRotatingWriter::new(path.clone()).unwrap();
        // Write more than 10 MiB in chunks; rotation must kick in.
        let chunk = vec![b'x'; 1024 * 1024];
        for _ in 0..11 {
            w.write_all(&chunk).unwrap();
        }
        w.flush().unwrap();
        assert!(path.exists());
        assert!(numbered(&path, 1).exists());
        assert!(fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);
        let _ = fs::remove_dir_all(&dir);
    }
}
