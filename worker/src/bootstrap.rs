//! First-run auto-bootstrap of isolated Python 3.12 + MuJoCo + FFmpeg.
//!
//! Everything is installed inside `%LOCALAPPDATA%\VivyWorker\` so the user
//! never needs to install Python, pip packages, or ffmpeg manually.

use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::config::Config;
use crate::log;

const UV_WIN_ZIP_URL: &str =
    "https://github.com/astral-sh/uv/releases/latest/download/uv-x86_64-pc-windows-msvc.zip";
const FFMPEG_WIN_ZIP_URL: &str = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";

const BOOTSTRAP_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const BOOTSTRAP_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_BOOTSTRAP_ZIP_BYTES: u64 = 200 * 1024 * 1024;
const MAX_EXTRACTED_BINARY_BYTES: u64 = 256 * 1024 * 1024;

/// Resolved runtime paths used to execute MuJoCo render scripts.
#[derive(Debug, Clone)]
pub struct RuntimeEnv {
    pub python_exe: PathBuf,
    pub scripts_dir: PathBuf,
    /// Optional directory (e.g. `<data_dir>/tools`) prepended to `PATH` so
    /// bundled `ffmpeg.exe` and `ffprobe.exe` are found automatically by the Python scripts.
    pub extra_path_dir: Option<PathBuf>,
    pub mujoco_version: String,
}

/// Ensure Python + `mujoco`/`numpy`/`pillow` and `ffmpeg` are ready.
/// Calls `on_progress` with short human-readable status lines for the tray UI.
pub fn ensure_runtime(
    data_dir: &Path,
    scripts_dir: PathBuf,
    cfg: &Config,
    mut on_progress: impl FnMut(&str),
) -> Result<RuntimeEnv, String> {
    let tools_dir = data_dir.join("tools");
    fs::create_dir_all(&tools_dir).map_err(|e| format!("create tools dir: {e}"))?;

    // 1. Resolve or bootstrap Python + MuJoCo venv.
    let python_exe = if !cfg.python_override.trim().is_empty() {
        PathBuf::from(cfg.python_override.trim())
    } else {
        bootstrap_python_venv(data_dir, &tools_dir, &mut on_progress)?
    };

    on_progress("Verifying MuJoCo runtime…");
    let mujoco_version = probe_mujoco_version(&python_exe)?;
    log::info(&format!(
        "Python runtime ready: {} (mujoco {})",
        python_exe.display(),
        mujoco_version
    ));

    // 2. Resolve or bootstrap ffmpeg.
    let extra_path_dir = ensure_ffmpeg(&tools_dir, cfg, &mut on_progress)?;

    Ok(RuntimeEnv {
        python_exe,
        scripts_dir,
        extra_path_dir,
        mujoco_version,
    })
}

fn bootstrap_python_venv(
    data_dir: &Path,
    tools_dir: &Path,
    on_progress: &mut impl FnMut(&str),
) -> Result<PathBuf, String> {
    let venv_dir = data_dir.join("venv");
    let venv_python = if cfg!(target_os = "windows") {
        venv_dir.join("Scripts").join("python.exe")
    } else {
        venv_dir.join("bin").join("python")
    };

    // Fast path: venv already exists and has mujoco + numpy + pillow.
    if venv_python.exists() && probe_mujoco_version(&venv_python).is_ok() {
        return Ok(venv_python);
    }

    // Locate or download `uv`.
    let uv_exe = ensure_uv(tools_dir, on_progress)?;
    let python_install_dir = data_dir.join("python-installs");
    fs::create_dir_all(&python_install_dir)
        .map_err(|e| format!("create python-installs dir: {e}"))?;

    if !venv_python.exists() {
        on_progress("Installing isolated Python 3.12…");
        log::info("Creating isolated Python 3.12 venv via uv…");
        let status = hidden_cmd(&uv_exe)
            .env("UV_PYTHON_INSTALL_DIR", &python_install_dir)
            .args(["venv", "--python", "3.12"])
            .arg(&venv_dir)
            .output()
            .map_err(|e| format!("failed to run uv venv: {e}"))?;
        if !status.status.success() {
            let err = String::from_utf8_lossy(&status.stderr);
            return Err(format!("uv venv failed: {}", err.trim()));
        }
    }

    on_progress("Installing MuJoCo, NumPy, and Pillow…");
    log::info("Installing mujoco, numpy, pillow into isolated venv…");
    let status = hidden_cmd(&uv_exe)
        .env("UV_PYTHON_INSTALL_DIR", &python_install_dir)
        .args(["pip", "install", "--python"])
        .arg(&venv_python)
        .args(["mujoco", "numpy", "pillow"])
        .output()
        .map_err(|e| format!("failed to run uv pip install: {e}"))?;
    if !status.status.success() {
        let err = String::from_utf8_lossy(&status.stderr);
        return Err(format!("uv pip install failed: {}", err.trim()));
    }

    Ok(venv_python)
}

fn ensure_uv(tools_dir: &Path, on_progress: &mut impl FnMut(&str)) -> Result<PathBuf, String> {
    let uv_name = if cfg!(target_os = "windows") {
        "uv.exe"
    } else {
        "uv"
    };
    let local_uv = tools_dir.join(uv_name);
    if local_uv.exists() {
        return Ok(local_uv);
    }

    // If `uv` is already installed on PATH, reuse it.
    if hidden_cmd(uv_name)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Ok(PathBuf::from(uv_name));
    }

    if !cfg!(target_os = "windows") {
        return Err(
            "uv not found on PATH; install uv or set python_override in config.toml".into(),
        );
    }

    on_progress("Downloading uv package manager…");
    log::info(&format!("Downloading uv from {UV_WIN_ZIP_URL}"));
    download_and_extract_binary(UV_WIN_ZIP_URL, "uv.exe", &local_uv)?;
    log::info(&format!("Installed uv to {}", local_uv.display()));
    Ok(local_uv)
}

fn has_cmd_on_path(cmd_name: &str) -> bool {
    hidden_cmd(cmd_name)
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn ensure_ffmpeg(
    tools_dir: &Path,
    cfg: &Config,
    on_progress: &mut impl FnMut(&str),
) -> Result<Option<PathBuf>, String> {
    if !cfg.ffmpeg_override.trim().is_empty() {
        let p = PathBuf::from(cfg.ffmpeg_override.trim());
        return Ok(p.parent().map(Path::to_path_buf));
    }

    let ffmpeg_name = if cfg!(target_os = "windows") {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let ffprobe_name = if cfg!(target_os = "windows") {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    let local_ffmpeg = tools_dir.join(ffmpeg_name);
    let local_ffprobe = tools_dir.join(ffprobe_name);

    if local_ffmpeg.exists() {
        if local_ffprobe.exists() || has_cmd_on_path(ffprobe_name) || !cfg!(target_os = "windows") {
            log::info(&format!("Using bundled ffmpeg: {}", local_ffmpeg.display()));
            return Ok(Some(tools_dir.to_path_buf()));
        }
        on_progress("Downloading FFprobe (one-time setup)…");
        log::info(&format!(
            "Bundled ffmpeg found without ffprobe; extracting ffprobe.exe from {FFMPEG_WIN_ZIP_URL}"
        ));
        download_and_extract_binaries(FFMPEG_WIN_ZIP_URL, &[("ffprobe.exe", &local_ffprobe)])?;
        log::info(&format!("Installed ffprobe to {}", local_ffprobe.display()));
        return Ok(Some(tools_dir.to_path_buf()));
    }

    if has_cmd_on_path(ffmpeg_name) {
        log::info("Using system ffmpeg from PATH");
        return Ok(None);
    }

    if !cfg!(target_os = "windows") {
        return Err(
            "ffmpeg not found on PATH; install ffmpeg or set ffmpeg_override in config.toml".into(),
        );
    }

    on_progress("Downloading FFmpeg & FFprobe (one-time setup)…");
    log::info(&format!(
        "Downloading FFmpeg & FFprobe from {FFMPEG_WIN_ZIP_URL}"
    ));
    download_and_extract_binaries(
        FFMPEG_WIN_ZIP_URL,
        &[
            ("ffmpeg.exe", &local_ffmpeg),
            ("ffprobe.exe", &local_ffprobe),
        ],
    )?;
    log::info(&format!(
        "Installed ffmpeg and ffprobe to {}",
        tools_dir.display()
    ));
    Ok(Some(tools_dir.to_path_buf()))
}

fn download_and_extract_binary(
    url: &str,
    wanted_filename: &str,
    dest: &Path,
) -> Result<(), String> {
    download_and_extract_binaries(url, &[(wanted_filename, dest)])
}

fn download_and_extract_binaries(url: &str, targets: &[(&str, &Path)]) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err(format!("refusing non-HTTPS bootstrap URL '{url}'"));
    }
    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(BOOTSTRAP_CONNECT_TIMEOUT))
        .timeout_global(Some(BOOTSTRAP_DOWNLOAD_TIMEOUT))
        .build()
        .new_agent();

    let response = agent
        .get(url)
        .header("User-Agent", "vivy-worker-bootstrap")
        .call()
        .map_err(|e| format!("download {url} failed: {e}"))?;

    let mut tmp = tempfile::tempfile().map_err(|e| format!("create temp file: {e}"))?;
    let mut reader = response
        .into_body()
        .into_reader()
        .take(MAX_BOOTSTRAP_ZIP_BYTES + 1);
    let written =
        io::copy(&mut reader, &mut tmp).map_err(|e| format!("save download {url}: {e}"))?;
    if written > MAX_BOOTSTRAP_ZIP_BYTES {
        return Err(format!(
            "download {url} exceeded {} MiB size cap",
            MAX_BOOTSTRAP_ZIP_BYTES / (1024 * 1024)
        ));
    }
    tmp.rewind()
        .map_err(|e| format!("rewind temp zip {url}: {e}"))?;

    extract_binaries_from_zip(tmp, url, targets)
}

fn extract_binaries_from_zip<R: io::Read + Seek>(
    reader: R,
    source_label: &str,
    targets: &[(&str, &Path)],
) -> Result<(), String> {
    let mut archive =
        zip::ZipArchive::new(reader).map_err(|e| format!("open zip from {source_label}: {e}"))?;
    let mut extracted = vec![false; targets.len()];

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("read zip entry: {e}"))?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        let base = name.rsplit('/').next().unwrap_or(&name);

        for (idx, (wanted_filename, dest)) in targets.iter().enumerate() {
            if extracted[idx] {
                continue;
            }
            if name.eq_ignore_ascii_case(wanted_filename)
                || base.eq_ignore_ascii_case(wanted_filename)
            {
                if entry.size() > MAX_EXTRACTED_BINARY_BYTES {
                    return Err(format!(
                        "{wanted_filename} exceeds {} MiB extraction cap",
                        MAX_EXTRACTED_BINARY_BYTES / (1024 * 1024)
                    ));
                }
                let tmp_dest = dest.with_extension("tmp");
                let mut out = File::create(&tmp_dest)
                    .map_err(|e| format!("create {}: {e}", dest.display()))?;
                let mut limited = (&mut entry).take(MAX_EXTRACTED_BINARY_BYTES + 1);
                let copy_res = io::copy(&mut limited, &mut out);
                drop(out);
                match copy_res {
                    Ok(n) if n <= MAX_EXTRACTED_BINARY_BYTES => {}
                    Ok(_) => {
                        let _ = fs::remove_file(&tmp_dest);
                        return Err(format!(
                            "{wanted_filename} exceeded {} MiB extraction cap",
                            MAX_EXTRACTED_BINARY_BYTES / (1024 * 1024)
                        ));
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&tmp_dest);
                        return Err(format!("extract {wanted_filename}: {e}"));
                    }
                }
                fs::rename(&tmp_dest, dest)
                    .map_err(|e| format!("move {} into place: {e}", dest.display()))?;
                extracted[idx] = true;
                break;
            }
        }
        if extracted.iter().all(|&done| done) {
            return Ok(());
        }
    }

    let missing: Vec<&str> = targets
        .iter()
        .zip(extracted.iter())
        .filter_map(|((wanted, _), &done)| (!done).then_some(*wanted))
        .collect();
    Err(format!(
        "{} not found inside {source_label}",
        missing.join(", ")
    ))
}

fn probe_mujoco_version(python_exe: &Path) -> Result<String, String> {
    let out = hidden_cmd(python_exe)
        .args(["-c", "import mujoco, numpy, PIL; print(mujoco.__version__)"])
        .output()
        .map_err(|e| format!("failed to run {}: {e}", python_exe.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Python missing mujoco/numpy/pillow: {}",
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn hidden_cmd(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_https_bootstrap_url() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("uv.exe");
        let err = download_and_extract_binaries("http://example.com/uv.zip", &[("uv.exe", &dest)])
            .unwrap_err();
        assert!(err.contains("non-HTTPS"), "{err}");
    }
}
