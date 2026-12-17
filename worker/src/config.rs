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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Start minimized to the system tray (no app window shown at launch).
    #[serde(default)]
    pub start_minimized: bool,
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

    /// Trim leading and trailing whitespace from string configuration fields.
    #[allow(dead_code)]
    pub fn trim_fields(&mut self) {
        self.host = self.host.trim().to_string();
        self.token = self.token.trim().to_string();
        self.python_override = self.python_override.trim().to_string();
        self.ffmpeg_override = self.ffmpeg_override.trim().to_string();
    }

    /// Validate all fields without mutating or silently clamping out-of-range values.
    #[allow(dead_code)]
    pub fn validate(&self) -> Result<(), String> {
        if self.host.trim().is_empty() {
            return Err("host must not be empty".into());
        }
        if self.host.chars().any(char::is_control) {
            return Err("host must not contain control characters".into());
        }
        if self.port == 0 {
            return Err("port must be between 1 and 65535".into());
        }
        if !is_valid_token(&self.token) {
            return Err(format!(
                "token must be at least {MIN_TOKEN_LEN} non-whitespace characters"
            ));
        }
        if self.token.chars().any(char::is_control) {
            return Err("token must not contain control characters".into());
        }
        if !(MIN_MAX_CONCURRENT..=MAX_MAX_CONCURRENT).contains(&self.max_concurrent) {
            return Err(format!(
                "max_concurrent must be between {MIN_MAX_CONCURRENT} and {MAX_MAX_CONCURRENT}"
            ));
        }
        if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&self.timeout_secs) {
            return Err(format!(
                "timeout_secs must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"
            ));
        }
        if self.python_override.chars().any(char::is_control) {
            return Err("python_override must not contain control characters".into());
        }
        if self.ffmpeg_override.chars().any(char::is_control) {
            return Err("ffmpeg_override must not contain control characters".into());
        }
        Ok(())
    }

    /// Returns `true` if any setting requiring a worker restart differs from `other`.
    ///
    /// Live-only flags (`auto_update`, `start_minimized`) do not require a restart.
    #[allow(dead_code)]
    pub fn structural_differs_from(&self, other: &Config) -> bool {
        self.host != other.host
            || self.port != other.port
            || self.token != other.token
            || self.max_concurrent != other.max_concurrent
            || self.timeout_secs != other.timeout_secs
            || self.python_override != other.python_override
            || self.ffmpeg_override != other.ffmpeg_override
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
        start_minimized: false,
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
         auto_update = false\n\
         start_minimized = false\n"
    );

    fs::write(&path, content).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    Ok((cfg, path, true))
}

/// Normalize string whitespace, validate, and atomically write `config.toml`.
#[allow(dead_code)]
pub fn save(path: &Path, cfg: &Config) -> Result<(), String> {
    let mut clean = cfg.clone();
    clean.trim_fields();
    clean.validate()?;

    let body =
        toml::to_string_pretty(&clean).map_err(|e| format!("failed to serialize config: {e}"))?;
    let content = format!(
        "# Vivy MuJoCo GPU Worker configuration\n\
         # Managed by Vivy Worker; manual edits take effect after restarting the worker.\n\n\
         {body}"
    );

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create config dir: {e}"))?;
    }

    let tmp_path = path.with_extension("toml.tmp");
    if let Err(e) = fs::write(&tmp_path, content) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write {}: {e}", tmp_path.display()));
    }
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to replace {}: {e}", path.display()));
    }

    Ok(())
}

/// Returns `true` if `--minimized` is present in the CLI arguments.
#[allow(dead_code)]
pub fn parse_minimized_arg<S: AsRef<str>>(args: impl IntoIterator<Item = S>) -> bool {
    args.into_iter().any(|arg| arg.as_ref() == "--minimized")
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

pub fn generate_token() -> Result<String, String> {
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

    fn valid_test_config() -> Config {
        Config {
            host: "100.64.0.10".into(),
            port: 8765,
            token: "0123456789abcdef0123456789abcdef".into(),
            max_concurrent: 2,
            timeout_secs: 60,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
            start_minimized: false,
        }
    }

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
        assert!(!cfg1.start_minimized);

        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("start_minimized = false"));

        let (cfg2, _, created2) = load_or_create(tmp.path()).unwrap();
        assert!(!created2);
        assert_eq!(cfg1, cfg2);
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

    #[test]
    fn validate_rejects_invalid_fields() {
        let base = valid_test_config();
        assert!(base.validate().is_ok());

        let mut bad = base.clone();
        bad.host = "   ".into();
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.port = 0;
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.token = "too-short".into();
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.max_concurrent = 0;
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.max_concurrent = MAX_MAX_CONCURRENT + 1;
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.timeout_secs = MIN_TIMEOUT_SECS - 1;
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.timeout_secs = MAX_TIMEOUT_SECS + 1;
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.python_override = "python3\n--bad".into();
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.ffmpeg_override = "ffmpeg\0exe".into();
        assert!(bad.validate().is_err());

        let mut ok_overrides = base;
        ok_overrides.python_override = r"C:\Python312\python.exe".into();
        ok_overrides.ffmpeg_override = "ffmpeg".into();
        assert!(ok_overrides.validate().is_ok());
    }

    #[test]
    fn trim_fields_strips_leading_and_trailing_whitespace() {
        let mut cfg = valid_test_config();
        cfg.host = "  100.64.0.10 \t".into();
        cfg.token = "\n0123456789abcdef0123456789abcdef  ".into();
        cfg.python_override = "  python3  ".into();
        cfg.ffmpeg_override = "  /usr/bin/ffmpeg ".into();

        cfg.trim_fields();
        assert_eq!(cfg.host, "100.64.0.10");
        assert_eq!(cfg.token, "0123456789abcdef0123456789abcdef");
        assert_eq!(cfg.python_override, "python3");
        assert_eq!(cfg.ffmpeg_override, "/usr/bin/ffmpeg");
    }

    #[test]
    fn save_writes_atomically_and_round_trips_windows_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let nested_dir = tmp.path().join("nested");
        let path = nested_dir.join("config.toml");

        let mut cfg = valid_test_config();
        cfg.host = " 100.64.0.42 ".into();
        cfg.python_override = r" C:\Python312\python.exe ".into();
        cfg.ffmpeg_override = r" C:\Program Files\ffmpeg\bin\ffmpeg.exe ".into();
        cfg.auto_update = true;
        cfg.start_minimized = true;

        save(&path, &cfg).unwrap();
        assert!(path.exists());
        assert!(!path.with_extension("toml.tmp").exists());

        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.starts_with("# Vivy MuJoCo GPU Worker configuration"));
        assert!(raw.contains("start_minimized = true"));

        let (reloaded, _, created) = load_or_create(&nested_dir).unwrap();
        assert!(!created);
        let mut expected = cfg.clone();
        expected.trim_fields();
        assert_eq!(reloaded, expected);

        // Out-of-range fields are rejected without overwriting existing file.
        let mut invalid = expected;
        invalid.timeout_secs = 9999;
        assert!(save(&path, &invalid).is_err());
        assert!(!path.with_extension("toml.tmp").exists());
        let (still_valid, _, _) = load_or_create(&nested_dir).unwrap();
        assert_eq!(still_valid.timeout_secs, 60);
    }

    #[test]
    fn structural_differs_from_ignores_live_only_flags() {
        let base = valid_test_config();
        let mut live_only = base.clone();
        live_only.auto_update = !base.auto_update;
        live_only.start_minimized = !base.start_minimized;
        assert!(!base.structural_differs_from(&live_only));

        let mut changed = base.clone();
        changed.host = "100.64.0.99".into();
        assert!(base.structural_differs_from(&changed));

        let mut changed = base.clone();
        changed.port = 9000;
        assert!(base.structural_differs_from(&changed));

        let mut changed = base.clone();
        changed.token = "fedcba9876543210fedcba9876543210".into();
        assert!(base.structural_differs_from(&changed));

        let mut changed = base.clone();
        changed.max_concurrent = 4;
        assert!(base.structural_differs_from(&changed));

        let mut changed = base.clone();
        changed.timeout_secs = 120;
        assert!(base.structural_differs_from(&changed));

        let mut changed = base.clone();
        changed.python_override = "python3".into();
        assert!(base.structural_differs_from(&changed));

        let mut changed = base.clone();
        changed.ffmpeg_override = "ffmpeg".into();
        assert!(base.structural_differs_from(&changed));
    }

    #[test]
    fn parse_minimized_arg_detects_flag() {
        assert!(!parse_minimized_arg(["vivy-worker.exe"]));
        assert!(!parse_minimized_arg([
            "vivy-worker.exe",
            "--minimized=true"
        ]));
        assert!(parse_minimized_arg(["vivy-worker.exe", "--minimized"]));
        assert!(parse_minimized_arg([
            "vivy-worker.exe",
            "--other",
            "--minimized"
        ]));
    }
}
