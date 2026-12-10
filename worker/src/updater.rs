//! Pull-only GitHub Release self-updater with SHA-256 verification.
//!
//! Security model:
//! - Hardcoded HTTPS origin (`https://github.com/cherryroots/vivy/releases/download/worker-latest/`).
//! - Completely independent of the VPS (the VPS can never trigger or supply an update).
//! - Verifies the downloaded `.exe` against the SHA-256 digest in `worker-manifest.json`
//!   before replacing the current binary.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::sync::RwLock;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::log;

const RELEASE_BASE: &str = "https://github.com/cherryroots/vivy/releases/download/worker-latest/";
const MANIFEST_URL: &str =
    "https://github.com/cherryroots/vivy/releases/download/worker-latest/worker-manifest.json";

/// Git commit SHA baked in at build time by `.github/workflows/worker-windows.yml`.
pub const CURRENT_COMMIT: &str = match option_env!("VIVY_WORKER_COMMIT") {
    Some(s) => s,
    None => "dev",
};

pub fn current_short_sha() -> &'static str {
    if CURRENT_COMMIT.len() >= 7 {
        &CURRENT_COMMIT[..7]
    } else {
        CURRENT_COMMIT
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseManifest {
    pub commit: String,
    pub short_sha: String,
    pub sha256: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub enum UpdateStatus {
    Unknown,
    UpToDate,
    Available(ReleaseManifest),
    Installing(String),
    Failed(String),
}

pub struct UpdateState {
    pub status: RwLock<UpdateStatus>,
}

impl UpdateState {
    pub fn new() -> Self {
        Self {
            status: RwLock::new(UpdateStatus::Unknown),
        }
    }

    pub fn get(&self) -> UpdateStatus {
        self.status
            .read()
            .map(|g| g.clone())
            .unwrap_or(UpdateStatus::Unknown)
    }

    pub fn set(&self, next: UpdateStatus) {
        if let Ok(mut g) = self.status.write() {
            *g = next;
        }
    }
}

/// Remove any leftover `vivy-worker.exe.old` from a previous self-update.
pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let old = exe.with_extension("exe.old");
        if old.exists() {
            let _ = fs::remove_file(&old);
        }
    }
}

/// Check GitHub Releases for a newer `vivy-worker.exe` build.
pub fn check_for_update() -> Result<Option<ReleaseManifest>, String> {
    let resp = ureq::get(MANIFEST_URL)
        .header("User-Agent", "vivy-worker-updater")
        .call()
        .map_err(|e| format!("fetch release manifest: {e}"))?;

    let mut body = String::new();
    resp.into_body()
        .into_reader()
        .take(32 * 1024)
        .read_to_string(&mut body)
        .map_err(|e| format!("read release manifest: {e}"))?;

    let manifest: ReleaseManifest =
        serde_json::from_str(&body).map_err(|e| format!("parse release manifest: {e}"))?;

    if !manifest.url.starts_with(RELEASE_BASE) {
        return Err(format!("rejected untrusted update URL '{}'", manifest.url));
    }
    if manifest.sha256.len() != 64 || !manifest.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("invalid sha256 in release manifest".into());
    }

    if CURRENT_COMMIT != "dev" && manifest.commit.eq_ignore_ascii_case(CURRENT_COMMIT) {
        return Ok(None);
    }

    Ok(Some(manifest))
}

/// Download, SHA-256 verify, swap the running Windows `.exe` in place, and launch
/// the new version. Returns `Ok(())` once the new process has been spawned so the
/// caller can exit cleanly.
#[cfg(target_os = "windows")]
pub fn download_and_apply(manifest: &ReleaseManifest) -> Result<(), String> {
    if !manifest.url.starts_with(RELEASE_BASE) {
        return Err("refusing untrusted update URL".into());
    }

    let current_exe =
        std::env::current_exe().map_err(|e| format!("resolve current exe path: {e}"))?;
    let new_exe = current_exe.with_extension("exe.new");
    let old_exe = current_exe.with_extension("exe.old");

    log::info(&format!(
        "Downloading Vivy Worker update {} from {}",
        manifest.short_sha, manifest.url
    ));

    let resp = ureq::get(&manifest.url)
        .header("User-Agent", "vivy-worker-updater")
        .call()
        .map_err(|e| format!("download update: {e}"))?;

    let mut out =
        File::create(&new_exe).map_err(|e| format!("create {}: {e}", new_exe.display()))?;
    let mut reader = resp.into_body().into_reader();
    io::copy(&mut reader, &mut out).map_err(|e| format!("save update: {e}"))?;
    drop(out);

    let actual_sha = sha256_file(&new_exe)?;
    if !actual_sha.eq_ignore_ascii_case(&manifest.sha256) {
        let _ = fs::remove_file(&new_exe);
        return Err(format!(
            "SHA-256 mismatch (expected {}, got {actual_sha})",
            manifest.sha256
        ));
    }

    log::info(&format!(
        "Verified update {} SHA-256 ({}); swapping binary…",
        manifest.short_sha, actual_sha
    ));

    // Windows allows renaming a running executable while it is open.
    if old_exe.exists() {
        let _ = fs::remove_file(&old_exe);
    }
    fs::rename(&current_exe, &old_exe).map_err(|e| format!("move current exe aside: {e}"))?;
    if let Err(e) = fs::rename(&new_exe, &current_exe) {
        // Roll back if moving the new binary into place fails.
        let _ = fs::rename(&old_exe, &current_exe);
        return Err(format!("activate new exe: {e}"));
    }

    std::process::Command::new(&current_exe)
        .spawn()
        .map_err(|e| format!("relaunch updated worker: {e}"))?;

    log::info("Launched updated Vivy Worker; exiting old instance");
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_files_with_sha256() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        fs::write(tmp.path(), b"hello vivy").unwrap();
        let h = sha256_file(tmp.path()).unwrap();
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
