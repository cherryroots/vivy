//! Worker configuration (`%LOCALAPPDATA%\VivyWorker\config.toml`).
//!
//! On first launch, auto-detects this machine's Tailscale IPv4 (`100.x.y.z`)
//! and generates a random 64-hex-char Bearer token so the user only needs to
//! paste two lines into the VPS `.env` file.

use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

/// Minimum length (in non-whitespace bytes) required for a worker Bearer token.
pub const MIN_TOKEN_LEN: usize = 16;
pub const MIN_MAX_CONCURRENT: usize = 1;
pub const MAX_MAX_CONCURRENT: usize = 16;
pub const MIN_TIMEOUT_SECS: u64 = 5;
pub const MAX_TIMEOUT_SECS: u64 = 300;

/// Returns `true` only if `token` has at least [`MIN_TOKEN_LEN`] non-whitespace bytes.
pub fn is_valid_token(token: &str) -> bool {
    token.trim().len() >= MIN_TOKEN_LEN
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// IP address to bind the HTTP server to (use your Tailscale 100.x.y.z IP).
    pub host: String,
    /// TCP port to listen on.
    pub port: u16,
    /// Shared Bearer token matching `VIVY_MUJOCO_REMOTE_TOKEN` on the VPS.
    pub token: String,
    /// Maximum simultaneous MuJoCo renders.
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,
    /// Per-render subprocess timeout in seconds.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Optional path to a custom Python interpreter (leave empty to use the
    /// worker's isolated auto-installed Python + MuJoCo venv).
    #[serde(default)]
    pub python_override: String,
    /// Optional path to a custom `ffmpeg` binary (leave empty to use PATH or
    /// the worker's auto-installed `ffmpeg.exe`).
    #[serde(default)]
    pub ffmpeg_override: String,
    /// Automatically download and install verified `vivy-worker.exe` updates
    /// from `github.com/cherryroots/vivy` releases (pull-only, SHA-256 checked).
    #[serde(default)]
    pub auto_update: bool,
}

fn default_max_concurrent() -> usize {
    2
}

fn default_timeout_secs() -> u64 {
    60
}

impl Config {
    /// Clamp concurrency and timeout fields to safe operational bounds.
    pub fn normalize(&mut self) {
        self.max_concurrent = self
            .max_concurrent
            .clamp(MIN_MAX_CONCURRENT, MAX_MAX_CONCURRENT);
        self.timeout_secs = self.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);
    }

    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    /// Two `.env` lines ready to paste into `/opt/vivy/.env` on the VPS.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn vps_env_snippet(&self) -> String {
        format!(
            "VIVY_MUJOCO_REMOTE_URL={}\nVIVY_MUJOCO_REMOTE_TOKEN={}",
            self.base_url(),
            self.token
        )
    }
}

/// Resolve the worker's persistent data directory.
/// - Windows: `%LOCALAPPDATA%\VivyWorker`
/// - Other OS: `$HOME/.local/share/vivy-worker`
pub fn data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.trim().is_empty()
    {
        return PathBuf::from(local).join("VivyWorker");
    }

    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".local/share/vivy-worker");
    }

    std::env::temp_dir().join("VivyWorker")
}

/// Load `config.toml` from `data_dir`, creating a sensible default if missing.
pub fn load_or_create(data_dir: &Path) -> Result<(Config, PathBuf, bool), String> {
    fs::create_dir_all(data_dir).map_err(|e| format!("failed to create data dir: {e}"))?;
    let path = data_dir.join("config.toml");

    if path.exists() {
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&raw).map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
        if !is_valid_token(&cfg.token) {
            return Err(format!(
                "invalid token in {}: must be at least {MIN_TOKEN_LEN} non-whitespace characters",
                path.display()
            ));
        }
        cfg.normalize();
        return Ok((cfg, path, false));
    }

    let detected_ip = detect_tailscale_ipv4();
    let host = detected_ip.clone().unwrap_or_else(|| "127.0.0.1".into());
    let token = generate_token()?;

    let cfg = Config {
        host: host.clone(),
        port: 8765,
        token: token.clone(),
        max_concurrent: default_max_concurrent(),
        timeout_secs: default_timeout_secs(),
        python_override: String::new(),
        ffmpeg_override: String::new(),
        auto_update: false,
    };

    let host_note = if detected_ip.is_some() {
        "# Auto-detected from `tailscale ip -4`."
    } else {
        "# Tailscale IP was not detected on first launch; replace 127.0.0.1 with your\n\
         # PC's Tailscale 100.x.y.z IP (run `tailscale ip -4`) and restart Vivy Worker."
    };

    let content = format!(
        "# Vivy MuJoCo GPU Worker configuration\n\
         # After editing this file, quit and relaunch Vivy Worker from the tray.\n\n\
         {host_note}\n\
         host = \"{host}\"\n\
         port = 8765\n\n\
         # Shared secret token. Copy these two lines into /opt/vivy/.env on your VPS:\n\
         #   VIVY_MUJOCO_REMOTE_URL=http://{host}:8765\n\
         #   VIVY_MUJOCO_REMOTE_TOKEN={token}\n\
         token = \"{token}\"\n\n\
         max_concurrent = 2\n\
         timeout_secs = 60\n\n\
         # Optional overrides (leave empty to use the worker's auto-installed tools).\n\
         python_override = \"\"\n\
         ffmpeg_override = \"\"\n\
         auto_update = false\n"
    );

    fs::write(&path, content).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    Ok((cfg, path, true))
}

/// Ask the local `tailscale` CLI for this machine's Tailscale IPv4 (`100.x.y.z`).
pub fn detect_tailscale_ipv4() -> Option<String> {
    let mut cmd = Command::new("tailscale");
    cmd.args(["ip", "-4"]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if let Ok(ip) = trimmed.parse::<Ipv4Addr>() {
            let [a, b, _, _] = ip.octets();
            // Tailscale CGNAT range: 100.64.0.0/10
            if a == 100 && (64..=127).contains(&b) {
                return Some(ip.to_string());
            }
        }
    }
    None
}

fn generate_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| format!("OS CSPRNG failed while generating worker token: {e}"))?;
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_64_hex_char_tokens() {
        let a = generate_token().unwrap();
        let b = generate_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn rejects_empty_or_short_tokens_on_load() {
        assert!(!is_valid_token(""));
        assert!(!is_valid_token("   "));
        assert!(!is_valid_token("short-token-123"));
        assert!(is_valid_token("0123456789abcdef"));

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, "host = \"127.0.0.1\"\nport = 8765\ntoken = \"\"\n").unwrap();
        let err = load_or_create(tmp.path()).unwrap_err();
        assert!(err.contains("at least 16"), "{err}");

        fs::write(
            &path,
            "host = \"127.0.0.1\"\nport = 8765\ntoken = \"too-short\"\n",
        )
        .unwrap();
        let err = load_or_create(tmp.path()).unwrap_err();
        assert!(err.contains("at least 16"), "{err}");
    }

    #[test]
    fn creates_and_reloads_config() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg1, path, created) = load_or_create(tmp.path()).unwrap();
        assert!(created);
        assert!(path.exists());
        assert_eq!(cfg1.port, 8765);
        assert_eq!(cfg1.token.len(), 64);

        let (cfg2, _, created2) = load_or_create(tmp.path()).unwrap();
        assert!(!created2);
        assert_eq!(cfg1.token, cfg2.token);
        assert_eq!(cfg1.host, cfg2.host);
        assert!(cfg2.vps_env_snippet().contains(&cfg2.base_url()));
        assert!(cfg2.vps_env_snippet().contains(&cfg2.token));
    }

    #[test]
    fn clamps_concurrency_and_timeout_bounds_on_load() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(
            &path,
            "host = \"127.0.0.1\"\nport = 8765\ntoken = \"0123456789abcdef\"\nmax_concurrent = 0\ntimeout_secs = 1\n",
        )
        .unwrap();
        let (cfg_low, _, _) = load_or_create(tmp.path()).unwrap();
        assert_eq!(cfg_low.max_concurrent, MIN_MAX_CONCURRENT);
        assert_eq!(cfg_low.timeout_secs, MIN_TIMEOUT_SECS);

        fs::write(
            &path,
            "host = \"127.0.0.1\"\nport = 8765\ntoken = \"0123456789abcdef\"\nmax_concurrent = 999\ntimeout_secs = 9999\n",
        )
        .unwrap();
        let (cfg_high, _, _) = load_or_create(tmp.path()).unwrap();
        assert_eq!(cfg_high.max_concurrent, MAX_MAX_CONCURRENT);
        assert_eq!(cfg_high.timeout_secs, MAX_TIMEOUT_SECS);
    }
}
