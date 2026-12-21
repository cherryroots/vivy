//! Shared wire protocol, framing, path validation, and SSRF IP checks for `vivy` and
//! `vivy-sandboxd`.
//!
//! Kept self-contained (only `tokio`, `serde`, `serde_json`, `anyhow`) so the standalone
//! `vivy-sandboxd` runner binary can include this module directly without linking Discord
//! or AI crates.

#![allow(dead_code)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Default Unix socket path shared by `vivy-sandboxd` and `vivy`.
pub const DEFAULT_SOCKET_PATH: &str = "/run/vivy-sandbox/sandbox.sock";
/// Maximum JSON control frame size (4 MiB). Large file payloads stream after the frame.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum single streamed input file size (250 MiB, matching Media Studio caps).
pub const MAX_INPUT_FILE_BYTES: u64 = 250 * 1024 * 1024;
/// Maximum total streamed input bytes in one request (500 MiB).
pub const MAX_TOTAL_INPUT_BYTES: u64 = 500 * 1024 * 1024;
/// Maximum single streamed output file size returned from the sandbox (100 MiB, Tier 3 Discord cap).
pub const MAX_OUTPUT_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Maximum total streamed output bytes returned from one run (150 MiB).
pub const MAX_TOTAL_OUTPUT_BYTES: u64 = 150 * 1024 * 1024;
/// Maximum total bytes across all files collected from `/work/out/page/` (10 MiB).
pub const MAX_PAGE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum number of files collected from `/work/out/page/`.
pub const MAX_PAGE_FILES: usize = 50;
/// Default wall-clock timeout for a sandbox run (seconds).
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
/// Hard maximum wall-clock timeout for a sandbox run (seconds).
pub const MAX_TIMEOUT_SECS: u64 = 180;
/// Default persistent workspace disk quota (4 GiB).
pub const DEFAULT_WORKSPACE_QUOTA_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Maximum stdout/stderr bytes captured per stream (64 KiB).
pub const MAX_STREAM_CAPTURE_BYTES: usize = 64 * 1024;

/// Interpreter used to execute a sandbox snippet or script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Bash,
    Python,
    Node,
}

impl Language {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" | "sh" | "shell" => Some(Self::Bash),
            "python" | "python3" | "py" => Some(Self::Python),
            "node" | "js" | "javascript" => Some(Self::Node),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Python => "python",
            Self::Node => "node",
        }
    }
}

/// Metadata for a streamed input file staged into `/work/inputs/<name>` (or `/work/<name>`
/// when `stage_in_work_root` is true, e.g. for `media_studio.py`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedInput {
    /// Relative path inside `/work/inputs/` (validated strictly against traversal).
    pub name: String,
    /// Exact byte length streamed immediately after the request frame.
    pub size: u64,
}

/// Top-level request frame sent by `vivy` to `vivy-sandboxd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Health,
    Run(RunRequest),
    RunTts(TtsJob),
    Workspace(WorkspaceRequest),
}

/// Trusted structured request for offline Kokoro-82M TTS synthesis.
///
/// Routed exclusively via [`DaemonRequest::RunTts`] so arbitrary `RunRequest` code
/// from `sandbox_run` can never access the warm Kokoro worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtsJob {
    pub user_id: String,
    pub text: String,
    #[serde(default = "default_tts_voice")]
    pub voice: String,
    #[serde(default = "default_tts_output")]
    pub output: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub request_id: Option<String>,
}

fn default_tts_voice() -> String {
    "af_heart".to_string()
}

fn default_tts_output() -> String {
    "read_aloud.mp3".to_string()
}

/// Request to execute code inside an isolated gVisor container.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRequest {
    /// Discord user ID (or `"apps"` for Apps menu) for per-user concurrency limits & audit logs.
    pub user_id: String,
    /// Persistent workspace identifier (e.g. `"guild_123"` or `"dm_456"`).
    /// `None` mounts no persistent `/workspace` (used for isolated `media_studio` runs).
    pub workspace_id: Option<String>,
    /// Execution language (`bash`, `python`, `node`).
    pub language: Language,
    /// Script or command body passed via stdin/script file (never interpolated into a shell).
    pub code: String,
    /// Optional stdin text fed directly to the script (e.g. JSON payload for `media_studio.py`).
    #[serde(default)]
    pub stdin_text: Option<String>,
    /// Whether to attach the container to the SSRF-proxied internal network. Default: false.
    #[serde(default)]
    pub network: bool,
    /// Wall-clock timeout in seconds (clamped to `1..=MAX_TIMEOUT_SECS`).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Input files streamed immediately after this JSON frame into `/work/inputs/<name>`.
    #[serde(default)]
    pub inputs: Vec<StagedInput>,
    /// Specific relative paths inside `/work/out/` (or `/work/`) to stream back to the caller.
    /// When empty, `vivy-sandboxd` still lists files found in `/work/out/` without streaming bytes.
    #[serde(default)]
    pub fetch_outputs: Vec<String>,
    /// Whether to collect `/work/out/page/` as a static page bundle and stream its files back.
    #[serde(default)]
    pub expect_page: bool,
    /// Optional correlation ID propagated from `vivy` to `vivy-sandboxd` logs.
    #[serde(default)]
    pub request_id: Option<String>,
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

/// Host-side operation on a server's persistent `/workspace` (no container spawned).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceRequest {
    pub workspace_id: String,
    pub action: WorkspaceAction,
    /// Optional correlation ID propagated from `vivy` to `vivy-sandboxd` logs.
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceAction {
    List {
        #[serde(default)]
        path: Option<String>,
    },
    Read {
        path: String,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    Delete {
        path: String,
    },
    /// Write a binary/text file into `/workspace/<path>`; raw bytes of length `size`
    /// stream immediately after the JSON request frame.
    Write {
        path: String,
        size: u64,
    },
    /// Read raw file bytes from `/workspace/<path>`; raw bytes of length `byte_size`
    /// stream immediately after the JSON response frame.
    ReadBytes {
        path: String,
        #[serde(default)]
        max_bytes: Option<u64>,
    },
    /// Metadata lookup for a single file or directory under `/workspace/<path>` without
    /// walking the parent directory (avoids the 500-entry `List` cap on large workspaces).
    Stat {
        path: String,
    },
    Usage,
}

/// Top-level response frame returned by `vivy-sandboxd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Health(HealthInfo),
    Run(RunResponse),
    Workspace(WorkspaceResponse),
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthInfo {
    pub version: String,
    pub runtime: String,
    pub image: String,
    pub active_jobs: usize,
    pub max_concurrent: usize,
    pub proxy_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputFileMeta {
    /// Relative path under `/work/out/` (e.g. `"chart.png"` or `"site/index.html"`).
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunResponse {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// All regular files discovered under `/work/out/` after the run.
    pub output_files: Vec<OutputFileMeta>,
    /// Subset of files whose raw bytes are streamed immediately after this response frame,
    /// in this exact order.
    pub fetched_files: Vec<OutputFileMeta>,
    /// Static page bundle files collected from `/work/out/page/` when `expect_page` was true,
    /// streamed immediately after `fetched_files` in this exact order.
    #[serde(default)]
    pub page_files: Vec<OutputFileMeta>,
    /// Proxy audit summary when `network: true`.
    #[serde(default)]
    pub network_hosts: Vec<String>,
    #[serde(default)]
    pub blocked_requests: usize,
    #[serde(default)]
    pub network_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceEntry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceResponse {
    pub used_bytes: u64,
    pub quota_bytes: u64,
    #[serde(default)]
    pub entries: Vec<WorkspaceEntry>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub deleted: bool,
    /// Number of raw file bytes streamed immediately after this response frame (for `ReadBytes`).
    #[serde(default)]
    pub byte_size: u64,
}

/// Writes one 4-byte length-prefixed JSON frame.
pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = serde_json::to_vec(value).context("serializing sandbox frame")?;
    if bytes.len() > MAX_FRAME_BYTES {
        bail!(
            "sandbox control frame too large ({} bytes, limit {})",
            bytes.len(),
            MAX_FRAME_BYTES
        );
    }
    let len = u32::try_from(bytes.len()).context("frame length overflow")?;
    writer
        .write_all(&len.to_be_bytes())
        .await
        .context("writing sandbox frame length")?;
    writer
        .write_all(&bytes)
        .await
        .context("writing sandbox frame body")?;
    Ok(())
}

/// Reads one 4-byte length-prefixed JSON frame.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .context("reading sandbox frame length")?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("invalid sandbox frame size: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .context("reading sandbox frame body")?;
    serde_json::from_slice(&buf).context("decoding sandbox JSON frame")
}

/// Validates a workspace ID (`guild_12345`, `dm_67890`): strictly `[a-z0-9_-]`, 1..=64 chars.
pub fn validate_workspace_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 {
        bail!("workspace ID must be 1–64 characters");
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        bail!("workspace ID contains invalid characters");
    }
    Ok(())
}

/// Validates and normalizes a relative file path (used for `/work/inputs`, `/work/out`,
/// `/workspace`, and published pages). Blocks absolute paths, `..`, backslashes, NUL bytes,
/// control characters, and hidden `.` traversal.
pub fn sanitize_rel_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty() {
        bail!("file path cannot be empty");
    }
    if trimmed.len() > 240 {
        bail!("file path is too long (max 240 chars)");
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == b'\\') {
        bail!("file path contains forbidden control characters or backslashes");
    }
    let path = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path segment"))?;
                if s.is_empty() || s == "." || s == ".." {
                    bail!("invalid path segment");
                }
                clean.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal or absolute path is forbidden: '{raw}'");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("file path cannot be empty");
    }
    Ok(clean)
}

/// Validates a slug prefix for `publish_page`: lowercase ASCII `[a-z0-9-]`, 1..=40 chars.
pub fn sanitize_page_slug(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if slug.len() >= 40 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "page".to_string()
    } else {
        slug
    }
}

/// Returns true ONLY if `ip` is a globally routable public unicast IP address.
///
/// Explicitly blocks:
/// - Loopback (`127.0.0.0/8`, `::1`)
/// - RFC1918 private LAN (`10/8`, `172.16/12`, `192.168/16`)
/// - CGNAT / Tailscale (`100.64.0.0/10`)
/// - Link-local / cloud metadata (`169.254.0.0/16`, `fe80::/10`)
/// - Unspecified, broadcast, multicast, documentation, benchmarking, reserved ranges
/// - IPv6 ULA (`fc00::/7`), non-global ranges, IPv4-mapped (`::ffff:...`), and NAT64
///   (`64:ff9b::...`) addresses targeting non-public IPv4 addresses.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _d] = v4.octets();
    // 0.0.0.0/8 (this network / unspecified)
    if a == 0 {
        return false;
    }
    // 10.0.0.0/8 (RFC1918)
    if a == 10 {
        return false;
    }
    // 100.64.0.0/10 (RFC6598 CGNAT — includes Tailscale 100.64.0.0–100.127.255.255)
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    // 127.0.0.0/8 (loopback)
    if a == 127 {
        return false;
    }
    // 169.254.0.0/16 (link-local & cloud metadata 169.254.169.254)
    if a == 169 && b == 254 {
        return false;
    }
    // 172.16.0.0/12 (RFC1918)
    if a == 172 && (16..=31).contains(&b) {
        return false;
    }
    // 192.0.0.0/24 (IETF protocol assignments) & 192.0.2.0/24 (TEST-NET-1)
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return false;
    }
    // 192.88.99.0/24 (6to4 relay anycast)
    if a == 192 && b == 88 && c == 99 {
        return false;
    }
    // 192.168.0.0/16 (RFC1918)
    if a == 192 && b == 168 {
        return false;
    }
    // 198.18.0.0/15 (benchmarking)
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    // 198.51.100.0/24 (TEST-NET-2)
    if a == 198 && b == 51 && c == 100 {
        return false;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    // 224.0.0.0/4 (multicast) and 240.0.0.0/4 (reserved + broadcast 255.255.255.255)
    if a >= 224 {
        return false;
    }
    true
}

fn is_public_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }
    let segs = v6.segments();
    // NAT64 well-known prefix 64:ff9b::/96 and local-use 64:ff9b:1::/48
    if segs[0] == 0x0064 && segs[1] == 0xff9b {
        if segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0 {
            let v4 = Ipv4Addr::new(
                (segs[6] >> 8) as u8,
                (segs[6] & 0xff) as u8,
                (segs[7] >> 8) as u8,
                (segs[7] & 0xff) as u8,
            );
            return is_public_ipv4(v4);
        }
        return false;
    }
    // Only allow IANA Global Unicast 2000::/3 (excludes ::, ::1, fc00::/7 ULA, fe80::/10
    // link-local, ff00::/8 multicast, 100::/64 discard, etc.).
    if (segs[0] & 0xe000) != 0x2000 {
        return false;
    }
    // 2001:db8::/32 (documentation)
    if segs[0] == 0x2001 && segs[1] == 0x0db8 {
        return false;
    }
    // 3fff::/20 (RFC 9637 documentation)
    if segs[0] == 0x3fff && segs[1] < 0x1000 {
        return false;
    }
    // 2001:0000::/23 special-purpose (Teredo, benchmarking, ORCHID, etc.)
    if segs[0] == 0x2001 && segs[1] < 0x0200 {
        return false;
    }
    // 2002::/16 (6to4 embedding IPv4)
    if segs[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        );
        return is_public_ipv4(v4);
    }
    true
}

/// Verifies a hostname is syntactically safe and not an internal/localhost name.
pub fn validate_proxy_host(host: &str) -> Result<()> {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h.is_empty() || h.len() > 253 {
        bail!("invalid proxy target host");
    }
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h.ends_with(".ts.net")
        || h.ends_with(".home.arpa")
    {
        bail!("access to internal hostname '{h}' is blocked");
    }
    if let Ok(ip) = h.parse::<IpAddr>()
        && !is_public_ip(ip)
    {
        bail!("access to non-public IP '{ip}' is blocked");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ip_blocks_all_private_tailscale_metadata_and_mapped_ranges() {
        let blocked = [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "100.82.110.124",
            "100.110.25.73",
            "100.127.255.254",
            "127.0.0.1",
            "127.0.0.53",
            "169.254.169.254",
            "172.16.0.1",
            "172.30.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "100::1",
            "fc00::1",
            "fd7a:115c:a1e0::9c2f:194a",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:100.82.110.124",
            "::ffff:169.254.169.254",
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:0001::1",
            "3fff::1",
        ];
        for raw in blocked {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(!is_public_ip(ip), "expected {raw} to be blocked");
        }

        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "142.250.185.78",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:1.1.1.1",
        ];
        for raw in allowed {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(is_public_ip(ip), "expected {raw} to be allowed");
        }
    }

    #[test]
    fn sanitize_rel_path_blocks_traversal_and_absolute() {
        assert_eq!(
            sanitize_rel_path("chart.png").unwrap(),
            PathBuf::from("chart.png")
        );
        assert_eq!(
            sanitize_rel_path("./sub/file.csv").unwrap(),
            PathBuf::from("sub/file.csv")
        );
        for bad in [
            "",
            "/",
            "/etc/passwd",
            "../secret",
            "a/../../b",
            "foo\\bar",
            "bad\0name",
            "bad\nname",
        ] {
            assert!(sanitize_rel_path(bad).is_err(), "expected '{bad}' to fail");
        }
    }

    #[test]
    fn validate_proxy_host_blocks_internal_names() {
        assert!(validate_proxy_host("docs.google.com").is_ok());
        assert!(validate_proxy_host("1.1.1.1").is_ok());
        for bad in [
            "localhost",
            "api.localhost",
            "metadata.google.internal",
            "win.tail1234.ts.net",
            "printer.local",
            "127.0.0.1",
            "100.82.110.124",
            "[::1]",
            "[fd7a:115c:a1e0::9c2f:194a]",
        ] {
            assert!(
                validate_proxy_host(bad).is_err(),
                "expected '{bad}' blocked"
            );
        }
    }

    #[test]
    fn sanitize_page_slug_normalizes() {
        assert_eq!(
            sanitize_page_slug("Weekly Movie Ratings!"),
            "weekly-movie-ratings"
        );
        assert_eq!(sanitize_page_slug("../../../etc"), "etc");
        assert_eq!(sanitize_page_slug("!!!"), "page");
    }

    #[test]
    fn run_request_and_response_default_page_and_request_id_fields() {
        let req_json = r#"{
            "user_id": "1",
            "workspace_id": "guild_2",
            "language": "python",
            "code": "print(1)"
        }"#;
        let req: RunRequest = serde_json::from_str(req_json).unwrap();
        assert!(!req.expect_page);
        assert_eq!(req.request_id, None);

        let ws_json = r#"{
            "workspace_id": "guild_2",
            "action": { "kind": "usage" }
        }"#;
        let ws_req: WorkspaceRequest = serde_json::from_str(ws_json).unwrap();
        assert_eq!(ws_req.request_id, None);

        let req_with_id = serde_json::from_str::<RunRequest>(
            r#"{"user_id":"1","workspace_id":null,"language":"python","code":"1","request_id":"abc123"}"#,
        )
        .unwrap();
        assert_eq!(req_with_id.request_id.as_deref(), Some("abc123"));

        let resp_json = r#"{
            "exit_code": 0,
            "timed_out": false,
            "duration_ms": 12,
            "stdout": "1\n",
            "stderr": "",
            "stdout_truncated": false,
            "stderr_truncated": false,
            "output_files": [],
            "fetched_files": []
        }"#;
        let resp: RunResponse = serde_json::from_str(resp_json).unwrap();
        assert!(resp.page_files.is_empty());

        let tts_req: DaemonRequest =
            serde_json::from_str(r#"{"op":"run_tts","user_id":"42","text":"Hello world"}"#)
                .unwrap();
        match tts_req {
            DaemonRequest::RunTts(job) => {
                assert_eq!(job.user_id, "42");
                assert_eq!(job.text, "Hello world");
                assert_eq!(job.voice, "af_heart");
                assert_eq!(job.output, "read_aloud.mp3");
                assert_eq!(job.timeout_secs, DEFAULT_TIMEOUT_SECS);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}
