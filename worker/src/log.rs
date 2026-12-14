//! Simple thread-safe file logger (`worker.log`).
//!
//! Because the Windows binary runs with `windows_subsystem = "windows"` (no
//! console window), all status and render diagnostics go to `worker.log` so
//! the user can inspect them from the tray menu's "Open Logs" action.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::Local;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

struct FileLogger {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    path: PathBuf,
    file: Mutex<std::fs::File>,
}

static LOGGER: OnceLock<FileLogger> = OnceLock::new();

pub fn init(data_dir: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(data_dir)?;
    let path = data_dir.join("worker.log");

    // Rotate once if the log grew past 5 MB on a previous run.
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() > MAX_LOG_BYTES
    {
        let backup = data_dir.join("worker.log.old");
        let _ = fs::rename(&path, backup);
    }

    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    let _ = LOGGER.set(FileLogger {
        path: path.clone(),
        file: Mutex::new(file),
    });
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

    if let Some(logger) = LOGGER.get()
        && let Ok(mut file) = logger.file.lock()
    {
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }

    #[cfg(not(target_os = "windows"))]
    eprint!("{line}");
}
