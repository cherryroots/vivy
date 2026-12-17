//! Wire protocol shared between `vivy` (client) and `vivy-agyd` (the isolated owner-only
//! Antigravity CLI runner daemon).
//!
//! Uses 4-byte big-endian length-prefixed JSON control frames over a Unix domain socket
//! (`/run/vivy-agy/agy.sock`), followed by raw binary payloads for staged input files and
//! collected output / page files.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// Default Unix socket path for `vivy-agyd`.
pub const DEFAULT_SOCKET_PATH: &str = "/run/vivy-agy/agy.sock";
/// Default wall-clock timeout for an Antigravity task in seconds (5 minutes).
#[allow(dead_code)]
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
/// Minimum allowed timeout in seconds.
pub const MIN_TIMEOUT_SECS: u64 = 15;
/// Maximum allowed timeout in seconds (10 minutes).
pub const MAX_TIMEOUT_SECS: u64 = 600;
/// Maximum JSON control frame size (4 MiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum size of one staged input file (100 MiB).
pub const MAX_INPUT_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Maximum total bytes across all staged input files in one task (200 MiB).
pub const MAX_TOTAL_INPUT_BYTES: u64 = 200 * 1024 * 1024;
/// Maximum size of one output file returned from `<job>/out/` (100 MiB).
pub const MAX_OUTPUT_FILE_BYTES: u64 = 100 * 1024 * 1024;
/// Maximum total bytes across all returned output files (100 MiB).
pub const MAX_TOTAL_OUTPUT_BYTES: u64 = 100 * 1024 * 1024;
/// Maximum number of non-page files returned from `<job>/out/`.
pub const MAX_OUTPUT_FILES: usize = 4;
/// Maximum total bytes across all files under `<job>/out/page/` (10 MiB).
pub const MAX_PAGE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum number of files under `<job>/out/page/`.
#[allow(dead_code)]
pub const MAX_PAGE_FILES: usize = 50;

/// Metadata for a single file streamed before or after an Antigravity run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMeta {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Health,
    Run(AgyRunRequest),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyRunRequest {
    /// Task prompt handed to `agy -p`.
    pub prompt: String,
    /// Optional model slug passed via `--model`.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional reasoning effort passed via `--effort` (`low|medium|high|xhigh|max`).
    #[serde(default)]
    pub effort: Option<String>,
    /// Optional conversation ID passed via `--conversation` to resume an earlier task.
    #[serde(default)]
    pub resume_conversation_id: Option<String>,
    /// Wall-clock timeout in seconds (`MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS`).
    pub timeout_secs: u64,
    /// Staged input files streamed immediately after this request frame into `<job>/inputs/`.
    #[serde(default)]
    pub inputs: Vec<FileMeta>,
    /// Whether the caller expects a static page bundle under `<job>/out/page/index.html`.
    #[serde(default)]
    pub expect_page: bool,
    /// Optional correlation ID propagated from `vivy` to `vivy-agyd` logs and `X-Request-Id`.
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DaemonResponse {
    Health(HealthInfo),
    Run(AgyRunResponse),
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthInfo {
    pub agy_version: String,
    pub logged_in: bool,
    pub active_jobs: usize,
    pub max_concurrent: usize,
    pub workspace_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct AgyUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub thinking_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyRunResponse {
    /// Terminal status from `agy --output-format json` (`SUCCESS`, `ERROR`, `TIMEOUT`, ...).
    pub status: String,
    /// Antigravity's final response text.
    pub response: String,
    /// Optional error message when `status != "SUCCESS"`.
    #[serde(default)]
    pub error: Option<String>,
    /// Conversation ID returned by `agy`, usable with `resume_conversation_id`.
    #[serde(default)]
    pub conversation_id: String,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Number of turns reported by `agy`.
    #[serde(default)]
    pub num_turns: u32,
    /// Token usage reported by `agy`, if present.
    #[serde(default)]
    pub usage: Option<AgyUsage>,
    /// Files collected from `<job>/out/` (excluding `page/`), streamed immediately after this frame.
    #[serde(default)]
    pub output_files: Vec<FileMeta>,
    /// Files collected from `<job>/out/page/`, streamed after `output_files`.
    #[serde(default)]
    pub page_files: Vec<FileMeta>,
}

/// Validates a relative path inside `inputs/`, `out/`, or `out/page/`, blocking traversal,
/// NUL bytes, control characters (`< 0x20`), backslashes, drive prefixes, and absolute paths.
pub fn sanitize_rel_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty() {
        bail!("file path cannot be empty");
    }
    if trimmed.len() > 240 {
        bail!("file path is too long");
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == b'\\') {
        bail!("file path contains forbidden control characters or backslashes");
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.is_empty() || s == "." || s == ".." {
                    bail!("invalid path segment in {raw:?}");
                }
                clean.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal or absolute path is not allowed: {raw:?}");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("file path cannot resolve to empty");
    }
    Ok(clean)
}

/// Validates an Antigravity conversation ID (alphanumeric, `-`, `_`, max 128 chars).
pub fn validate_conversation_id(raw: &str) -> Result<&str> {
    let id = raw.trim();
    if id.is_empty() || id.len() > 128 {
        bail!("conversation ID must be 1–128 characters");
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("conversation ID contains invalid characters");
    }
    Ok(id)
}

/// Validates a reasoning effort level accepted by `agy --effort`.
pub fn validate_effort(raw: &str) -> Result<&str> {
    let effort = raw.trim();
    match effort {
        "low" | "medium" | "high" | "xhigh" | "max" => Ok(effort),
        _ => bail!("effort must be one of: low, medium, high, xhigh, max"),
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let bytes = serde_json::to_vec(msg).context("serializing agy daemon frame")?;
    if bytes.len() > MAX_CONTROL_FRAME_BYTES {
        bail!("control frame exceeds {} bytes", MAX_CONTROL_FRAME_BYTES);
    }
    let len = (bytes.len() as u32).to_be_bytes();
    w.write_all(&len).await.context("writing frame length")?;
    w.write_all(&bytes).await.context("writing frame payload")?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> Result<T> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)
        .await
        .context("reading frame length")?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CONTROL_FRAME_BYTES {
        bail!("invalid control frame length: {len}");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)
        .await
        .context("reading frame payload")?;
    serde_json::from_slice(&buf).context("decoding agy daemon frame")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_rel_path_blocks_traversal() {
        assert_eq!(
            sanitize_rel_path("charts/plot.png").unwrap(),
            PathBuf::from("charts/plot.png")
        );
        assert_eq!(
            sanitize_rel_path("./charts/plot.png").unwrap(),
            PathBuf::from("charts/plot.png")
        );
        for bad in [
            "../secret",
            "/etc/passwd",
            "a\\b",
            "",
            "bad\0name",
            "bad\nname",
            "bad\rname",
            "bad\tname",
            "bad\x1fname",
        ] {
            assert!(sanitize_rel_path(bad).is_err(), "expected {bad:?} rejected");
        }
    }

    #[test]
    fn conversation_id_and_effort_validation() {
        assert_eq!(
            validate_conversation_id("055a398f-db14-4c5f-abbb-1bf03f8120a7").unwrap(),
            "055a398f-db14-4c5f-abbb-1bf03f8120a7"
        );
        assert!(validate_conversation_id("../bad").is_err());
        assert!(validate_conversation_id("").is_err());
        assert_eq!(validate_effort("high").unwrap(), "high");
        assert!(validate_effort("turbo").is_err());
    }

    #[test]
    fn agy_run_request_defaults_request_id_to_none() {
        let legacy = r#"{
            "prompt": "analyze data",
            "timeout_secs": 120
        }"#;
        let req: AgyRunRequest = serde_json::from_str(legacy).unwrap();
        assert_eq!(req.request_id, None);
        assert!(!req.expect_page);

        let with_id = serde_json::from_str::<AgyRunRequest>(
            r#"{"prompt":"hi","timeout_secs":60,"request_id":"req_abc123"}"#,
        )
        .unwrap();
        assert_eq!(with_id.request_id.as_deref(), Some("req_abc123"));
    }
}
