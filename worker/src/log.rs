//! Simple thread-safe file logger (`worker.log`).
//!
//! Because the Windows binary runs with `windows_subsystem = "windows"` (no
//! console window), all status and render diagnostics go to `worker.log` so
//! the user can inspect them from the tray menu's "Open Logs" action.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::Local;
use serde::Serialize;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const MAX_SEED_READ_BYTES: u64 = 256 * 1024;

pub const MAX_RING_ENTRIES: usize = 1_000;
pub const SEED_LOG_LINES: usize = 200;

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogEntry {
    pub seq: u64,
    pub ts: String,
    pub level: String,
    pub msg: String,
}

pub(crate) struct LogRing {
    entries: VecDeque<LogEntry>,
    max_entries: usize,
    next_seq: u64,
}

impl LogRing {
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(max_entries.min(MAX_RING_ENTRIES)),
            max_entries,
            next_seq: 1,
        }
    }

    pub(crate) fn push(&mut self, ts: String, level: String, msg: String) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.max_entries == 0 {
            return seq;
        }
        while self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        self.entries.push_back(LogEntry {
            seq,
            ts,
            level,
            msg,
        });
        seq
    }

    pub(crate) fn seed_from_file(&mut self, path: &Path, max_lines: usize) {
        if max_lines == 0 {
            return;
        }
        let Ok(mut file) = File::open(path) else {
            return;
        };
        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if file_len == 0 {
            return;
        }

        let start_offset = file_len.saturating_sub(MAX_SEED_READ_BYTES);
        if start_offset > 0 && file.seek(SeekFrom::Start(start_offset)).is_err() {
            return;
        }

        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return;
        }

        let lossy = String::from_utf8_lossy(&buf);
        let text = if file_len > MAX_SEED_READ_BYTES {
            match lossy.find('\n') {
                Some(idx) => &lossy[idx + 1..],
                None => "",
            }
        } else {
            &lossy
        };

        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        let skip = lines.len().saturating_sub(max_lines);
        for raw in &lines[skip..] {
            let (ts, level, msg) = parse_log_line(raw);
            self.push(ts, level, msg);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn entries_since(&self, after_seq: u64) -> (Vec<LogEntry>, u64) {
        let latest = self.next_seq.saturating_sub(1);
        let entries = self
            .entries
            .iter()
            .filter(|entry| entry.seq > after_seq)
            .cloned()
            .collect();
        (entries, latest)
    }

    #[allow(dead_code)]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}

fn is_log_timestamp(ts: &str) -> bool {
    let b = ts.as_bytes();
    if b.len() != 19 {
        return false;
    }
    b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && b.iter()
            .enumerate()
            .all(|(idx, ch)| matches!(idx, 4 | 7 | 10 | 13 | 16) || ch.is_ascii_digit())
}

pub(crate) fn parse_log_line(raw: &str) -> (String, String, String) {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix('[')
        && let Some((ts, rest)) = after_open.split_once("] [")
        && let Some((level, msg)) = rest.split_once(']')
        && is_log_timestamp(ts)
        && !level.trim().is_empty()
    {
        let msg = msg.strip_prefix(' ').unwrap_or(msg).to_string();
        return (ts.to_string(), level.trim().to_string(), msg);
    }
    (String::new(), "INFO".to_string(), trimmed.to_string())
}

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
static LOG_RING: OnceLock<Mutex<LogRing>> = OnceLock::new();

fn log_ring() -> &'static Mutex<LogRing> {
    LOG_RING.get_or_init(|| Mutex::new(LogRing::new(MAX_RING_ENTRIES)))
}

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
    if LOGGER.set(logger).is_ok()
        && let Ok(mut ring) = log_ring().lock()
    {
        ring.seed_from_file(&path, SEED_LOG_LINES);
    }
    Ok(path)
}

#[allow(dead_code)]
pub fn entries_since(after_seq: u64) -> (Vec<LogEntry>, u64) {
    match log_ring().lock() {
        Ok(ring) => ring.entries_since(after_seq),
        Err(_) => (Vec::new(), 0),
    }
}

#[allow(dead_code)]
pub fn clear_memory_ring() {
    if let Ok(mut ring) = log_ring().lock() {
        ring.clear();
    }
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
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let line = format!("[{ts}] [{level}] {msg}\n");

    if let Some(logger) = LOGGER.get() {
        logger.write_formatted(&line);
    }

    #[cfg(not(target_os = "windows"))]
    eprint!("{line}");

    if let Ok(mut ring) = log_ring().lock() {
        ring.push(ts, level.to_string(), msg.to_string());
    }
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

    #[test]
    fn ring_caps_at_max_entries_and_preserves_monotonic_seq() {
        let mut ring = LogRing::new(MAX_RING_ENTRIES);
        for i in 1..=1_050 {
            let seq = ring.push(
                "2026-12-17 10:00:00".into(),
                "INFO".into(),
                format!("msg {i}"),
            );
            assert_eq!(seq, i as u64);
        }

        let (all, latest) = ring.entries_since(0);
        assert_eq!(latest, 1_050);
        assert_eq!(all.len(), MAX_RING_ENTRIES);
        assert_eq!(all.first().unwrap().seq, 51);
        assert_eq!(all.first().unwrap().msg, "msg 51");
        assert_eq!(all.last().unwrap().seq, 1_050);
        assert_eq!(all.last().unwrap().msg, "msg 1050");
    }

    #[test]
    fn entries_since_returns_strictly_newer_entries() {
        let mut ring = LogRing::new(10);
        ring.push("2026-12-17 10:00:00".into(), "INFO".into(), "one".into());
        ring.push("2026-12-17 10:00:01".into(), "WARN".into(), "two".into());
        ring.push("2026-12-17 10:00:02".into(), "ERROR".into(), "three".into());

        let (delta, latest) = ring.entries_since(1);
        assert_eq!(latest, 3);
        assert_eq!(delta.len(), 2);
        assert_eq!(delta[0].seq, 2);
        assert_eq!(delta[0].msg, "two");
        assert_eq!(delta[1].seq, 3);
        assert_eq!(delta[1].msg, "three");

        let (empty, latest_same) = ring.entries_since(3);
        assert!(empty.is_empty());
        assert_eq!(latest_same, 3);
    }

    #[test]
    fn parse_log_line_parses_structured_and_unstructured_lines() {
        let (ts, level, msg) =
            parse_log_line("[2026-12-17 18:37:43] [WARN] [req=abc] render took 12s\n");
        assert_eq!(ts, "2026-12-17 18:37:43");
        assert_eq!(level, "WARN");
        assert_eq!(msg, "[req=abc] render took 12s");

        let (ts2, level2, msg2) = parse_log_line("  unstructured python stderr line  \r\n");
        assert_eq!(ts2, "");
        assert_eq!(level2, "INFO");
        assert_eq!(msg2, "unstructured python stderr line");

        let (ts3, level3, msg3) = parse_log_line("[not-a-timestamp] [ERR] raw");
        assert_eq!(ts3, "");
        assert_eq!(level3, "INFO");
        assert_eq!(msg3, "[not-a-timestamp] [ERR] raw");
    }

    #[test]
    fn seed_from_file_loads_trailing_lines_and_handles_large_files() {
        let tmp = tempfile::tempdir().unwrap();
        let small_path = tmp.path().join("small.log");
        let mut small_content = String::new();
        for i in 1..=249 {
            small_content.push_str(&format!("[2026-12-17 10:00:00] [INFO] line {i}\n"));
        }
        small_content.push_str("unstructured tail line\n");
        fs::write(&small_path, small_content).unwrap();

        let mut ring = LogRing::new(MAX_RING_ENTRIES);
        ring.seed_from_file(&small_path, SEED_LOG_LINES);
        let (entries, latest) = ring.entries_since(0);
        assert_eq!(latest, 200);
        assert_eq!(entries.len(), SEED_LOG_LINES);
        assert_eq!(entries.first().unwrap().msg, "line 51");
        assert_eq!(entries.last().unwrap().ts, "");
        assert_eq!(entries.last().unwrap().level, "INFO");
        assert_eq!(entries.last().unwrap().msg, "unstructured tail line");

        // Large file (> 256 KiB): verify tail read discards partial first line cleanly.
        let large_path = tmp.path().join("large.log");
        let mut large_bytes = Vec::new();
        for i in 1..=5_000 {
            let line = format!(
                "[2026-12-17 10:00:00] [INFO] padded-entry-{i:04} 0123456789abcdef0123456789abcdef\n"
            );
            large_bytes.extend_from_slice(line.as_bytes());
        }
        assert!(large_bytes.len() as u64 > MAX_SEED_READ_BYTES);
        fs::write(&large_path, large_bytes).unwrap();

        let mut large_ring = LogRing::new(MAX_RING_ENTRIES);
        large_ring.seed_from_file(&large_path, SEED_LOG_LINES);
        let (large_entries, _) = large_ring.entries_since(0);
        assert_eq!(large_entries.len(), SEED_LOG_LINES);
        assert_eq!(
            large_entries.first().unwrap().msg,
            "padded-entry-4801 0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            large_entries.last().unwrap().msg,
            "padded-entry-5000 0123456789abcdef0123456789abcdef"
        );
    }

    #[test]
    fn clear_empties_memory_ring_without_touching_disk_or_resetting_seq() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("worker.log");
        let original = "[2026-12-17 10:00:00] [INFO] kept on disk\n";
        fs::write(&path, original).unwrap();

        let mut ring = LogRing::new(MAX_RING_ENTRIES);
        ring.seed_from_file(&path, SEED_LOG_LINES);
        assert_eq!(ring.entries_since(0).0.len(), 1);

        ring.clear();
        let (after_clear, latest_after_clear) = ring.entries_since(0);
        assert!(after_clear.is_empty());
        assert_eq!(latest_after_clear, 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let next_seq = ring.push(
            "2026-12-17 10:00:05".into(),
            "INFO".into(),
            "after clear".into(),
        );
        assert_eq!(next_seq, 2);
        let (after_push, latest_after_push) = ring.entries_since(1);
        assert_eq!(latest_after_push, 2);
        assert_eq!(after_push.len(), 1);
        assert_eq!(after_push[0].seq, 2);
        assert_eq!(after_push[0].msg, "after clear");
    }
}
