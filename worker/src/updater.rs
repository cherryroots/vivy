//! Pull-only GitHub Release self-updater with SHA-256 verification.
//!
//! Security model:
//! - Hardcoded HTTPS origin (`https://github.com/cherryroots/vivy/releases/download/worker-latest/`).
//! - Release download URL suffix must be a single safe filename (no path separators, traversal,
//!   query strings, or fragments).
//! - Completely independent of the VPS (the VPS can never trigger or supply an update).
//! - Downloads with strict HTTP timeouts and byte caps, and verifies the SHA-256 digest in
//!   `worker-manifest.json` *before* shutting down the worker or swapping the running binary.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::log;

const RELEASE_BASE: &str = "https://github.com/cherryroots/vivy/releases/download/worker-latest/";
const MANIFEST_URL: &str =
    "https://github.com/cherryroots/vivy/releases/download/worker-latest/worker-manifest.json";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_MANIFEST_BYTES: usize = 32 * 1024;
const MAX_UPDATE_BYTES: u64 = 128 * 1024 * 1024;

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
    #[serde(default)]
    #[allow(dead_code)]
    pub version: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum UpdateStatus {
    Unknown,
    UpToDate,
    Available(ReleaseManifest),
    Installing(String),
    Failed,
}

pub struct UpdateState {
    pub status: RwLock<UpdateStatus>,
    worker_state: Mutex<Option<Weak<crate::server::WorkerState>>>,
}

impl UpdateState {
    pub fn new() -> Self {
        Self {
            status: RwLock::new(UpdateStatus::Unknown),
            worker_state: Mutex::new(None),
        }
    }

    pub fn bind_worker_state(&self, state: &Arc<crate::server::WorkerState>) {
        let mut guard = self.worker_state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(Arc::downgrade(state));
    }

    #[allow(dead_code)]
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
        if let Some(weak) = self
            .worker_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
        {
            weak.bump_state_rev();
        }
    }
}

/// A downloaded, SHA-256-verified update binary ready to be swapped into place once the
/// worker's HTTP server and hot pool have stopped.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct StagedUpdate {
    pub current_exe: PathBuf,
    pub new_exe: PathBuf,
    pub old_exe: PathBuf,
    pub short_sha: String,
    pub sha256: String,
}

fn http_agent(global_timeout: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(global_timeout))
        .build();
    config.new_agent()
}

/// Validates that `url` starts with [`RELEASE_BASE`] and ends in a single safe filename
/// (no `/`, `\`, `..`, `?`, `#`, whitespace, or control characters).
pub fn validate_release_url(url: &str) -> Result<&str, String> {
    let Some(suffix) = url.strip_prefix(RELEASE_BASE) else {
        return Err(format!("rejected untrusted update URL '{url}'"));
    };
    if suffix.is_empty()
        || suffix.len() > 128
        || suffix == "."
        || suffix == ".."
        || suffix.contains("..")
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(format!("rejected unsafe update filename in URL '{url}'"));
    }
    Ok(suffix)
}

fn copy_bounded<R: Read, W: io::Write>(
    mut reader: R,
    writer: &mut W,
    max_bytes: u64,
    label: &str,
) -> Result<u64, String> {
    let mut limited = (&mut reader).take(max_bytes.saturating_add(1));
    let written = io::copy(&mut limited, writer).map_err(|e| format!("save {label}: {e}"))?;
    if written > max_bytes {
        return Err(format!(
            "{label} exceeded maximum allowed size ({max_bytes} bytes)"
        ));
    }
    Ok(written)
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
    let agent = http_agent(MANIFEST_TIMEOUT);
    let resp = agent
        .get(MANIFEST_URL)
        .header("User-Agent", "vivy-worker-updater")
        .call()
        .map_err(|e| format!("fetch release manifest: {e}"))?;

    let mut body = Vec::new();
    copy_bounded(
        resp.into_body().into_reader(),
        &mut body,
        MAX_MANIFEST_BYTES as u64,
        "release manifest",
    )?;
    let body_str =
        String::from_utf8(body).map_err(|e| format!("release manifest is not UTF-8: {e}"))?;

    let manifest: ReleaseManifest =
        serde_json::from_str(&body_str).map_err(|e| format!("parse release manifest: {e}"))?;

    validate_release_url(&manifest.url)?;
    if manifest.sha256.len() != 64 || !manifest.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("invalid sha256 in release manifest".into());
    }

    if CURRENT_COMMIT != "dev" && manifest.commit.eq_ignore_ascii_case(CURRENT_COMMIT) {
        return Ok(None);
    }

    Ok(Some(manifest))
}

/// Download and SHA-256 verify the update binary while the worker continues serving normally.
/// Only after this returns `Ok(StagedUpdate)` should the caller shut down the HTTP server
/// and hot pool and call [`apply_and_relaunch`].
#[allow(dead_code)]
pub fn download_and_verify(manifest: &ReleaseManifest) -> Result<StagedUpdate, String> {
    validate_release_url(&manifest.url)?;
    if manifest.sha256.len() != 64 || !manifest.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("invalid sha256 in release manifest".into());
    }

    let current_exe =
        std::env::current_exe().map_err(|e| format!("resolve current exe path: {e}"))?;
    let new_exe = current_exe.with_extension("exe.new");
    let old_exe = current_exe.with_extension("exe.old");

    log::info(&format!(
        "Downloading Vivy Worker update {} from {}",
        manifest.short_sha, manifest.url
    ));

    let agent = http_agent(DOWNLOAD_TIMEOUT);
    let resp = agent
        .get(&manifest.url)
        .header("User-Agent", "vivy-worker-updater")
        .call()
        .map_err(|e| format!("download update: {e}"))?;

    let mut out =
        File::create(&new_exe).map_err(|e| format!("create {}: {e}", new_exe.display()))?;
    let copy_res = copy_bounded(
        resp.into_body().into_reader(),
        &mut out,
        MAX_UPDATE_BYTES,
        "update binary",
    );
    drop(out);
    if let Err(err) = copy_res {
        let _ = fs::remove_file(&new_exe);
        return Err(err);
    }

    let actual_sha = match sha256_file(&new_exe) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(&new_exe);
            return Err(e);
        }
    };
    if !actual_sha.eq_ignore_ascii_case(&manifest.sha256) {
        let _ = fs::remove_file(&new_exe);
        return Err(format!(
            "SHA-256 mismatch (expected {}, got {actual_sha})",
            manifest.sha256
        ));
    }

    log::info(&format!(
        "Verified update {} SHA-256 ({actual_sha})",
        manifest.short_sha
    ));

    Ok(StagedUpdate {
        current_exe,
        new_exe,
        old_exe,
        short_sha: manifest.short_sha.clone(),
        sha256: actual_sha,
    })
}

/// Swap the already-verified update binary into place and launch the new Windows executable.
/// Callers must have already shut down the HTTP server and waited for its port to close.
#[cfg(target_os = "windows")]
pub fn apply_and_relaunch(staged: StagedUpdate) -> Result<(), String> {
    log::info(&format!(
        "Swapping binary for verified update {} ({})…",
        staged.short_sha, staged.sha256
    ));

    // Windows allows renaming a running executable while it is open.
    if staged.old_exe.exists() {
        let _ = fs::remove_file(&staged.old_exe);
    }
    fs::rename(&staged.current_exe, &staged.old_exe)
        .map_err(|e| format!("move current exe aside: {e}"))?;
    if let Err(e) = fs::rename(&staged.new_exe, &staged.current_exe) {
        // Roll back if moving the new binary into place fails.
        let _ = fs::rename(&staged.old_exe, &staged.current_exe);
        return Err(format!("activate new exe: {e}"));
    }

    if let Err(e) = std::process::Command::new(&staged.current_exe).spawn() {
        // Roll back to the previous working executable if the new binary fails to launch.
        let failed_exe = staged.current_exe.with_extension("exe.failed");
        let _ = fs::remove_file(&failed_exe);
        let _ = fs::rename(&staged.current_exe, &failed_exe);
        let _ = fs::rename(&staged.old_exe, &staged.current_exe);
        return Err(format!("relaunch updated worker: {e}"));
    }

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
        assert_eq!(
            h,
            "79f80805baea9df0ccc790b1e266d9864c9e0527270022e22361bc2d27855772"
        );
    }

    #[test]
    fn parses_release_manifest_with_and_without_version() {
        let v1 = r#"{
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "short_sha": "0123456",
            "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "url": "https://github.com/cherryroots/vivy/releases/download/worker-latest/vivy-worker.exe"
        }"#;
        let m1: ReleaseManifest = serde_json::from_str(v1).unwrap();
        assert_eq!(m1.short_sha, "0123456");
        assert_eq!(m1.version, None);

        let v2 = r#"{
            "version": "0.2.0",
            "commit": "fedcba9876543210fedcba9876543210fedcba98",
            "short_sha": "fedcba9",
            "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "url": "https://github.com/cherryroots/vivy/releases/download/worker-latest/vivy-worker.exe"
        }"#;
        let m2: ReleaseManifest = serde_json::from_str(v2).unwrap();
        assert_eq!(m2.version.as_deref(), Some("0.2.0"));
        assert_eq!(m2.short_sha, "fedcba9");
    }

    #[test]
    fn validate_release_url_accepts_only_single_safe_filename() {
        assert_eq!(
            validate_release_url(&format!("{RELEASE_BASE}vivy-worker.exe")).unwrap(),
            "vivy-worker.exe"
        );
        assert_eq!(
            validate_release_url(&format!("{RELEASE_BASE}vivy_worker-0.1.0.exe")).unwrap(),
            "vivy_worker-0.1.0.exe"
        );

        for bad in [
            "https://evil.example/vivy-worker.exe",
            RELEASE_BASE,
            &format!("{RELEASE_BASE}."),
            &format!("{RELEASE_BASE}.."),
            &format!("{RELEASE_BASE}../other-tag/evil.exe"),
            &format!("{RELEASE_BASE}sub/dir.exe"),
            &format!("{RELEASE_BASE}sub\\dir.exe"),
            &format!("{RELEASE_BASE}vivy-worker.exe?redirect=https://evil.example"),
            &format!("{RELEASE_BASE}vivy-worker.exe#frag"),
            &format!("{RELEASE_BASE}bad name.exe"),
        ] {
            assert!(
                validate_release_url(bad).is_err(),
                "expected untrusted/unsafe URL to be rejected: {bad}"
            );
        }
    }

    #[test]
    fn copy_bounded_enforces_max_bytes() {
        let src = vec![b'a'; 100];
        let mut dst = Vec::new();
        assert_eq!(
            copy_bounded(src.as_slice(), &mut dst, 100, "test").unwrap(),
            100
        );
        assert_eq!(dst.len(), 100);

        let big = vec![b'b'; 101];
        let mut dst2 = Vec::new();
        let err = copy_bounded(big.as_slice(), &mut dst2, 100, "test").unwrap_err();
        assert!(err.contains("exceeded maximum"), "{err}");
    }
}
