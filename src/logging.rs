//! Logging: `tracing` to `<state dir>/server.log` (rotating, 10 MiB x 5)
//! and to stderr, in the format `<ts> <LEVEL> <target> <msg>` with
//! local-time timestamps (`YYYY-MM-DD HH:MM:SS,mmm`).
//!
//! `tracing-appender` only offers time-based rotation, so size-based
//! rotation is implemented here by [`SizeRotatingWriter`]: when the current
//! file would exceed 10 MiB it is rotated to `server.log.1` … `server.log.5`
//! (oldest dropped).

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
        rotate_file(&inner.path);
        inner.file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&inner.path)
            .ok();
        inner.bytes_written = 0;
    }
}

/// Rotate `path` to `path.1`, shifting existing backups up and
/// dropping the oldest beyond [`BACKUP_COUNT`] (keeps `.1`..`.5`).
/// The caller must not hold the file open (renames on Windows) and
/// recreates `path` itself if it wants a fresh file. Missing files
/// are skipped; rename errors are ignored (logging must not fail
/// the server).
pub fn rotate_file(path: &Path) {
    for i in (1..=BACKUP_COUNT).rev() {
        let src = if i == 1 {
            path.to_path_buf()
        } else {
            numbered(path, i - 1)
        };
        let dst = numbered(path, i);
        if src.exists() {
            let _ = fs::rename(&src, &dst);
        }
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

/// Format events as `<ts> <LEVEL> <target> <msg>`.
struct LogFormat;

impl<S, N> FormatEvent<S, N> for LogFormat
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

/// Initialise logging: file appender to `log_path` (the state dir's
/// `server.log`) plus stderr. Must be called once. It is called after
/// the CLI token check, so a refused token leaves no log side effect.
pub fn init(log_path: &std::path::Path) {
    let file_writer = SizeRotatingWriter::new(log_path.to_path_buf()).expect("open server.log");
    let file_layer = fmt::layer()
        .event_format(LogFormat)
        .with_ansi(false)
        .with_writer(file_writer);
    let stderr_layer = fmt::layer()
        .event_format(LogFormat)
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

    #[test]
    fn rotate_file_keeps_five_backups() {
        let dir = std::env::temp_dir().join("pc-mcp-rotate-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.log");
        fs::write(&path, "current").unwrap();
        for i in 1..=BACKUP_COUNT {
            fs::write(numbered(&path, i), format!("backup{i}")).unwrap();
        }
        rotate_file(&path);
        assert!(!path.exists(), "rotate_file does not recreate the file");
        assert_eq!(fs::read_to_string(numbered(&path, 1)).unwrap(), "current");
        for i in 2..=BACKUP_COUNT {
            assert_eq!(
                fs::read_to_string(numbered(&path, i)).unwrap(),
                format!("backup{}", i - 1)
            );
        }
        assert!(!numbered(&path, BACKUP_COUNT + 1).exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
