//! Simple thread-safe file logger (`worker.log`).
//!
//! Because the Windows binary runs with `windows_subsystem = "windows"` (no
//! console window), all status and render diagnostics go to `worker.log` so
//! the user can inspect them from the tray menu's "Open Logs" action.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::Local;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

struct LogFileState {
    file: Option<File>,
    bytes_written: u64,
}

struct FileLogger {
    path: PathBuf,
    max_bytes: u64,
    state: Mutex<LogFileState>,
}

impl FileLogger {
    fn open(path: PathBuf, max_bytes: u64) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let bytes_written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            max_bytes,
            state: Mutex::new(LogFileState {
                file: Some(file),
                bytes_written,
            }),
        })
    }

    fn write_formatted(&self, line: &str) {
        if let Ok(mut guard) = self.state.lock() {
            let line_len = line.len() as u64;
            if guard.bytes_written > 0
                && guard.bytes_written.saturating_add(line_len) > self.max_bytes
            {
                if let Some(mut old_file) = guard.file.take() {
                    let _ = old_file.flush();
                }
                // Close handle before renaming; remove `.old` first so Windows `rename` succeeds.
                let backup = rotation_backup_path(&self.path);
                if backup.exists() {
                    let _ = fs::remove_file(&backup);
                }
                let _ = fs::rename(&self.path, &backup);
                if let Ok(new_file) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                {
                    guard.bytes_written = new_file.metadata().map(|m| m.len()).unwrap_or(0);
                    guard.file = Some(new_file);
                } else {
                    guard.bytes_written = 0;
                }
            }

            let wrote = if let Some(file) = guard.file.as_mut() {
                let ok = file.write_all(line.as_bytes()).is_ok();
                let _ = file.flush();
                ok
            } else {
                false
            };
            if wrote {
                guard.bytes_written = guard.bytes_written.saturating_add(line_len);
            }
        }
    }
}

fn rotation_backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

static LOGGER: OnceLock<FileLogger> = OnceLock::new();

pub fn init(data_dir: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(data_dir)?;
    let path = data_dir.join("worker.log");

    // Rotate once if the log grew past 5 MB on a previous run.
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() > MAX_LOG_BYTES
    {
        let backup = rotation_backup_path(&path);
        if backup.exists() {
            let _ = fs::remove_file(&backup);
        }
        let _ = fs::rename(&path, backup);
    }

    let logger = FileLogger::open(path.clone(), MAX_LOG_BYTES)?;
    let _ = LOGGER.set(logger);
    Ok(path)
}

#[cfg(target_os = "windows")]
pub fn log_path() -> Option<PathBuf> {
    LOGGER.get().map(|l| l.path.clone())
}

pub fn info(msg: &str) {
    write_line("INFO", msg);
}

pub fn warn(msg: &str) {
    write_line("WARN", msg);
}

pub fn error(msg: &str) {
    write_line("ERROR", msg);
}

fn write_line(level: &str, msg: &str) {
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{ts}] [{level}] {msg}\n");

    if let Some(logger) = LOGGER.get() {
        logger.write_formatted(&line);
    }

    #[cfg(not(target_os = "windows"))]
    eprint!("{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_log_at_runtime_when_exceeding_max_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker.log");
        let backup = rotation_backup_path(&path);
        fs::write(&backup, b"stale old backup").unwrap();

        let logger = FileLogger::open(path.clone(), 100).unwrap();
        logger.write_formatted(&"a".repeat(60));
        assert!(path.exists());
        assert_eq!(fs::read(&backup).unwrap(), b"stale old backup");

        // Writing another 60 bytes exceeds the 100-byte limit and triggers rotation.
        logger.write_formatted(&"b".repeat(60));
        assert_eq!(fs::read(&backup).unwrap(), "a".repeat(60).as_bytes());
        assert_eq!(fs::read(&path).unwrap(), "b".repeat(60).as_bytes());

        // Second rotation overwrites `.old` cleanly.
        logger.write_formatted(&"c".repeat(60));
        assert_eq!(fs::read(&backup).unwrap(), "b".repeat(60).as_bytes());
        assert_eq!(fs::read(&path).unwrap(), "c".repeat(60).as_bytes());
    }
}
