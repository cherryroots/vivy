//! Windows-specific desktop helpers:
//! - "Run on startup" toggle via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! - Opening log/config/data paths in the default Windows viewer
//! - Copying the VPS `.env` snippet to the Windows clipboard via `clip.exe`

#![cfg(target_os = "windows")]

use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

use crate::bootstrap::hidden_cmd;

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "VivyWorker";

static STARTUP_CACHED: OnceLock<AtomicBool> = OnceLock::new();

fn query_run_on_startup_registry() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey_with_flags(RUN_SUBKEY, KEY_READ) else {
        return false;
    };
    key.get_value::<String, _>(VALUE_NAME).is_ok()
}

/// Returns `true` if `VivyWorker` is registered in the current user's Run key (cached after first read).
pub fn is_run_on_startup() -> bool {
    STARTUP_CACHED
        .get_or_init(|| AtomicBool::new(query_run_on_startup_registry()))
        .load(Ordering::Relaxed)
}

/// Format the Windows Run registry command line so auto-started workers launch minimized.
pub fn startup_command_line(exe: &Path) -> String {
    format!("\"{}\" --minimized", exe.display())
}

/// Enable or disable running `vivy-worker.exe` when the user signs in to Windows.
pub fn set_run_on_startup(enabled: bool) -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey_with_flags(RUN_SUBKEY, KEY_READ | KEY_WRITE)
        .map_err(|e| format!("open Run registry key: {e}"))?;

    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("resolve exe path: {e}"))?;
        let cmd = startup_command_line(&exe);
        key.set_value(VALUE_NAME, &cmd)
            .map_err(|e| format!("set Run registry value: {e}"))?;
    } else if let Err(e) = key.delete_value(VALUE_NAME)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("delete Run registry value: {e}"));
    }

    if let Some(cached) = STARTUP_CACHED.get() {
        cached.store(enabled, Ordering::Relaxed);
    } else {
        let _ = STARTUP_CACHED.set(AtomicBool::new(enabled));
    }

    Ok(())
}

/// Open a file (like `worker.log` or `config.toml`) in its default Windows app.
pub fn open_file(path: &Path) {
    let _ = hidden_cmd("cmd")
        .args(["/c", "start", ""])
        .arg(path)
        .spawn();
}

/// Open a directory in Windows Explorer.
pub fn open_folder(path: &Path) {
    let _ = hidden_cmd("explorer").arg(path).spawn();
}

/// Copy plain text to the Windows clipboard using built-in `clip.exe`.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut child = hidden_cmd("clip")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to launch clip.exe: {e}"))?;

    let write_res = if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())
    } else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("failed to open clip.exe stdin".into());
    };

    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for clip.exe: {e}"))?;
    write_res.map_err(|e| format!("failed to write to clip.exe stdin: {e}"))?;
    if !status.success() {
        return Err(format!("clip.exe exited with {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_command_line_quotes_exe_and_appends_minimized() {
        assert_eq!(
            startup_command_line(Path::new(r"C:\VivyWorker\vivy-worker.exe")),
            r#""C:\VivyWorker\vivy-worker.exe" --minimized"#
        );
        assert_eq!(
            startup_command_line(Path::new(r"C:\Program Files\Vivy Worker\vivy-worker.exe")),
            r#""C:\Program Files\Vivy Worker\vivy-worker.exe" --minimized"#
        );
    }
}
