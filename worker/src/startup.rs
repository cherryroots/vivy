//! Windows-specific desktop helpers:
//! - "Run on startup" toggle via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! - Opening log/config/data paths in the default Windows viewer
//! - Copying the VPS `.env` snippet to the Windows clipboard via `clip.exe`

#![cfg(target_os = "windows")]

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};

use crate::bootstrap::hidden_cmd;

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "VivyWorker";

/// Returns `true` if `VivyWorker` is registered in the current user's Run key.
pub fn is_run_on_startup() -> bool {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey_with_flags(RUN_SUBKEY, KEY_READ) else {
        return false;
    };
    key.get_value::<String, _>(VALUE_NAME).is_ok()
}

/// Enable or disable running `vivy-worker.exe` when the user signs in to Windows.
pub fn set_run_on_startup(enabled: bool) -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey_with_flags(RUN_SUBKEY, KEY_READ | KEY_WRITE)
        .map_err(|e| format!("open Run registry key: {e}"))?;

    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("resolve exe path: {e}"))?;
        let quoted = format!("\"{}\"", exe.display());
        key.set_value(VALUE_NAME, &quoted)
            .map_err(|e| format!("set Run registry value: {e}"))?;
    } else if let Err(e) = key.delete_value(VALUE_NAME)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("delete Run registry value: {e}"));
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
pub fn copy_to_clipboard(text: &str) {
    if let Ok(mut child) = hidden_cmd("clip").stdin(Stdio::piped()).spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}
