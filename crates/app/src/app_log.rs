//! Persists UI log records to `<data>/logs/basalt-ui.log` next to stderr.
//!
//! Double-clicked GUI runs have no console, so info/debug trails (hub fallback,
//! resume, startup recovery) used to be lost. This module keeps the env_logger
//! stderr stream and tees every record into an append-only file under the
//! portable data directory. Every failure mode degrades to stderr-only output
//! instead of panicking.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use parking_lot::Mutex;

/// Rotate `basalt-ui.log` into `basalt-ui.log.1` once it reaches this size.
pub(crate) const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// File name of the persistent UI log inside the platform logs directory.
pub(crate) const LOG_FILE_NAME: &str = "basalt-ui.log";

/// Writes each record to stderr and, while healthy, to the log file.
///
/// File errors disable the file sink in place so a broken disk or a deleted
/// directory can never panic from inside the logger itself.
struct TeeWriter {
    file: Mutex<Option<File>>,
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = {
            let mut stderr = io::stderr();
            stderr.write(buf)?
        };
        let mut guard = self.file.lock();
        if let Some(file) = guard.as_mut()
            && file.write_all(&buf[..written]).is_err()
        {
            // Degrade to stderr-only; later records skip the dead sink.
            *guard = None;
        }
        drop(guard);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        {
            let mut stderr = io::stderr();
            stderr.flush()?;
        }
        let mut guard = self.file.lock();
        if let Some(file) = guard.as_mut()
            && file.flush().is_err()
        {
            *guard = None;
        }
        drop(guard);
        Ok(())
    }
}

/// Rotates `path` to `path.1` when it reached `max_bytes`, then opens it for
/// appending. A failed rotation degrades to continued appending; nothing here
/// panics so logger bootstrap stays safe on locked or read-only directories.
fn rotate_and_open(path: &Path, max_bytes: u64) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let oversized = std::fs::metadata(path).is_ok_and(|meta| meta.len() >= max_bytes);
    if oversized {
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("log");
        let backup = path.with_file_name(format!("{stem}.log.1"));
        // Replace any previous backup so only one rotated generation survives;
        // when rotation fails, appending to the oversized file still works.
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::rename(path, &backup);
    }
    OpenOptions::new().create(true).append(true).open(path)
}

/// Builds the tee writer over `logs_dir`, returning `None` when the log file
/// cannot be prepared. Tests exercise this directly to avoid the once-only
/// process-global logger.
fn build_writer(logs_dir: &Path, max_bytes: u64) -> Option<TeeWriter> {
    rotate_and_open(&logs_dir.join(LOG_FILE_NAME), max_bytes)
        .map(|file| TeeWriter {
            file: Mutex::new(Some(file)),
        })
        .ok()
}

/// Initializes the global logger: stderr plus an append-only file under
/// `basalt_platform::paths::logs_dir()`. Replaces the plain stderr
/// `env_logger` bootstrap in `run()`; RUST_LOG filtering is unchanged.
pub(crate) fn init() {
    let logs_dir = basalt_platform::paths::logs_dir().ok();
    let writer = logs_dir
        .as_deref()
        .and_then(|dir| build_writer(dir, MAX_LOG_BYTES));
    let degraded = writer.is_none();
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    if let Some(writer) = writer {
        builder.target(env_logger::Target::Pipe(Box::new(writer)));
    }
    if builder.try_init().is_err() {
        return;
    }
    if degraded {
        let location = logs_dir.as_deref().map_or_else(
            || "logs dir unavailable".to_owned(),
            |dir| dir.display().to_string(),
        );
        log::warn!("file logging disabled; writing to stderr only ({location})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).expect("read log file")
    }

    #[test]
    fn rotates_oversized_log_and_keeps_one_backup() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let logs = dir.path().join("logs");
        std::fs::create_dir_all(&logs).expect("create logs dir");
        let log_path = logs.join(LOG_FILE_NAME);
        std::fs::write(&log_path, b"old generation\n").expect("seed log");

        let writer = build_writer(&logs, 4).expect("writer");
        writer
            .file
            .lock()
            .as_mut()
            .expect("file")
            .write_all(b"new line\n")
            .expect("write");
        drop(writer);

        assert_eq!(read(&logs.join("basalt-ui.log.1")), "old generation\n");
        assert_eq!(read(&log_path), "new line\n");
    }

    #[test]
    fn overwrites_previous_backup_on_rotation() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let logs = dir.path().join("logs");
        std::fs::create_dir_all(&logs).expect("create logs dir");
        std::fs::write(logs.join(LOG_FILE_NAME), b"second\n").expect("seed log");
        std::fs::write(logs.join("basalt-ui.log.1"), b"first\n").expect("seed backup");

        let writer = build_writer(&logs, 4).expect("writer");
        drop(writer);

        assert_eq!(read(&logs.join("basalt-ui.log.1")), "second\n");
    }

    #[test]
    fn appends_without_rotating_below_threshold() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let logs = dir.path().join("logs");
        std::fs::create_dir_all(&logs).expect("create logs dir");
        std::fs::write(logs.join(LOG_FILE_NAME), b"keep me\n").expect("seed log");

        let writer = build_writer(&logs, 1024).expect("writer");
        writer
            .file
            .lock()
            .as_mut()
            .expect("file")
            .write_all(b"appended\n")
            .expect("write");
        drop(writer);

        assert_eq!(read(&logs.join(LOG_FILE_NAME)), "keep me\nappended\n");
        assert!(!logs.join("basalt-ui.log.1").exists());
    }

    #[test]
    fn creates_missing_logs_dir_and_writes_through_writer() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let logs = dir.path().join("nested").join("logs");

        let mut writer = build_writer(&logs, MAX_LOG_BYTES).expect("writer");
        writer.write_all(b"hello from test\n").expect("write");
        writer.flush().expect("flush");
        drop(writer);

        assert_eq!(read(&logs.join(LOG_FILE_NAME)), "hello from test\n");
    }

    #[test]
    fn writer_keeps_stderr_when_file_sink_disappears() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let logs = dir.path().join("logs");
        let mut writer = build_writer(&logs, MAX_LOG_BYTES).expect("writer");
        // Simulate a sink dropped by an earlier write error: no panic allowed.
        *writer.file.lock() = None;
        writer.write_all(b"stderr only\n").expect("write");
        writer.flush().expect("flush");
        assert!(writer.file.lock().is_none());
    }

    #[test]
    fn build_writer_fails_for_unusable_logs_dir() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        // A regular file where a directory is required makes create_dir_all fail.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").expect("seed file");
        assert!(build_writer(&blocker, MAX_LOG_BYTES).is_none());
    }
}
