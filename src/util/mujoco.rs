//! Shared headless MuJoCo runner: validates MJCF XML, invokes Python simulation scripts
//! with a JSON stdin/stdout protocol, and returns rendered MP4 videos.
//!
//! Nothing here knows about a specific feature, so both chat tools (like `simulate_physics`)
//! and games can share the same runner.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tracing::{Instrument as _, info, info_span, warn};

use crate::util::{env_key, http};

/// Maximum MJCF XML size in bytes (64 KB).
pub const MAX_MJCF_BYTES: usize = 64 * 1024;

/// Default maximum rendered MP4 size in bytes when callers don't supply a guild-specific limit
/// (20 MiB, Discord's standard unboosted upload cap).
pub const DEFAULT_MAX_VIDEO_BYTES: usize = 20 * 1024 * 1024;

/// Default script timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Maximum serialized HTTP JSON body sent to the remote GPU worker (safely under the worker's
/// 280 MB `MAX_BODY_BYTES` limit). Larger jobs skip remote upload and run locally instead.
const MAX_REMOTE_BODY_BYTES: usize = 275 * 1024 * 1024;

/// Maximum stdout/stderr bytes retained per stream from a local MuJoCo Python process (1 MiB).
const MAX_LOCAL_OUTPUT_BYTES: usize = 1024 * 1024;

/// Top-level payload keys whose values are local output file paths to transfer back from a remote worker.
const REMOTE_OUTPUT_KEYS: [&str; 8] = [
    "output_mp4",
    "output_png",
    "output_file",
    "output_gif",
    "output_audio",
    "preview_png",
    "keyframe_png",
    "final_keyframe_png",
];

/// Default frame rate for `render_mjcf`.
const DEFAULT_FPS: u32 = 24;

/// Relative path to the headless MuJoCo render script.
const RENDER_SCRIPT: &str = "scripts/mujoco_render.py";

/// At most this many MuJoCo Python processes run at once, so concurrent requests don't
/// saturate the server's CPU.
const MAX_CONCURRENT_RUNS: usize = 2;
static RUNS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_RUNS);

/// Configuration for running headless MuJoCo Python scripts.
#[derive(Debug, Clone)]
pub struct Runner {
    /// Python executable path or name (e.g. `"python3"` or `"/path/to/venv/bin/python"`).
    pub python: String,
    /// Maximum time a script may run before being killed, in seconds.
    pub timeout_secs: u64,
}

impl Default for Runner {
    fn default() -> Self {
        Self {
            python: default_python(),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl Runner {
    /// Builds a runner from optional config overrides, falling back to `VIVY_MUJOCO_PYTHON`
    /// and then `"python3"`.
    pub fn from_config(python: Option<&str>, timeout_secs: u64) -> Self {
        let python = python
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(default_python);
        Self {
            python,
            timeout_secs: timeout_secs.max(1),
        }
    }
}

fn default_python() -> String {
    env_key("VIVY_MUJOCO_PYTHON").unwrap_or_else(|| "python3".to_string())
}

/// Validates untrusted MJCF XML before passing it to MuJoCo.
///
/// Rejects oversized XML, external file references (`<include>`, `<plugin>`, `<extension>`,
/// all `file*` attributes including `filefront`/`fileback`/`fileleft`/`fileright`/`fileup`/
/// `filedown`/`filegrid`, plus `meshdir`, `texturedir`, `assetdir`, `content_type`), and XML
/// entity declarations so model-written MJCF can never read arbitrary files or load native
/// plugins on the server or GPU worker.
pub fn validate_mjcf(xml: &str) -> Result<(), String> {
    if xml.trim().is_empty() {
        return Err("MJCF XML is empty".to_string());
    }
    if xml.len() > MAX_MJCF_BYTES {
        return Err(format!(
            "MJCF XML is too large ({} bytes; maximum is {} bytes)",
            xml.len(),
            MAX_MJCF_BYTES
        ));
    }

    let lower = xml.to_ascii_lowercase();

    if !lower.contains("<mujoco") {
        return Err("MJCF XML must contain a <mujoco> root element".to_string());
    }

    if lower.contains("<!entity") || lower.contains("<!doctype") {
        return Err("MJCF XML must not contain DOCTYPE or ENTITY declarations".to_string());
    }

    for tag in ["include", "plugin", "extension"] {
        if contains_tag(&lower, tag) {
            return Err(format!("MJCF XML must not use <{tag}> elements"));
        }
    }

    if let Some(attr) = contains_attribute_prefix(&lower, "file") {
        return Err(format!(
            "MJCF XML must not use the '{attr}' attribute (external file references are forbidden)"
        ));
    }

    for attr in ["meshdir", "texturedir", "assetdir", "content_type"] {
        if contains_attribute(&lower, attr) {
            return Err(format!(
                "MJCF XML must not use the '{attr}' attribute (external file references are forbidden)"
            ));
        }
    }

    Ok(())
}

/// Returns `true` if `lower` contains an XML opening tag `<name` (allowing whitespace
/// between `<` and `name`, followed by whitespace, `>`, or `/`).
fn contains_tag(lower: &str, name: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if lower[j..].starts_with(name) {
                let after = j + name.len();
                if after == bytes.len()
                    || bytes[after].is_ascii_whitespace()
                    || bytes[after] == b'>'
                    || bytes[after] == b'/'
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Returns the matched attribute name if `lower` contains an XML attribute starting with
/// `prefix` (e.g. `file`, `filefront`, `filegrid`) followed by optional whitespace and `=`.
fn contains_attribute_prefix<'a>(lower: &'a str, prefix: &str) -> Option<&'a str> {
    let bytes = lower.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(prefix) {
        let start = search_from + rel;
        let mut attr_end = start + prefix.len();
        let boundary_before = start == 0
            || !(bytes[start - 1].is_ascii_alphanumeric()
                || bytes[start - 1] == b'_'
                || bytes[start - 1] == b'-');
        if boundary_before {
            while attr_end < bytes.len()
                && (bytes[attr_end].is_ascii_alphanumeric()
                    || bytes[attr_end] == b'_'
                    || bytes[attr_end] == b'-')
            {
                attr_end += 1;
            }
            let mut after = attr_end;
            while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                after += 1;
            }
            if after < bytes.len() && bytes[after] == b'=' {
                return Some(&lower[start..attr_end]);
            }
        }
        search_from = start + prefix.len();
    }
    None
}

/// Returns `true` if `lower` contains an XML attribute `name=` (allowing whitespace before
/// `=`, and requiring a non-identifier boundary before `name`).
fn contains_attribute(lower: &str, name: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(name) {
        let start = search_from + rel;
        let end = start + name.len();
        let boundary_before = start == 0
            || !(bytes[start - 1].is_ascii_alphanumeric()
                || bytes[start - 1] == b'_'
                || bytes[start - 1] == b'-');
        if boundary_before {
            let mut after = end;
            while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                after += 1;
            }
            if after < bytes.len() && bytes[after] == b'=' {
                return true;
            }
        }
        search_from = end;
    }
    false
}

/// Resolves a script path relative to the current working directory, falling back to the
/// crate manifest directory so tests work regardless of cwd.
fn resolve_script_path(script_rel_path: &str) -> PathBuf {
    let direct = Path::new(script_rel_path);
    if direct.exists() {
        return direct.to_path_buf();
    }
    let from_manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join(script_rel_path);
    if from_manifest.exists() {
        return from_manifest;
    }
    direct.to_path_buf()
}

#[derive(Debug)]
enum RemoteError {
    /// Worker is offline, unreachable, paused/bootstrapping (HTTP 503), or job exceeded
    /// remote upload size limit: safe and desirable to fall back to local Python.
    FallbackEligible(anyhow::Error),
    /// Deterministic script/validation/4xx/timeout error: return immediately without
    /// wasting local VPS CPU re-running the same failing job.
    Deterministic(anyhow::Error),
}

/// Generates a 16-char lowercase hex correlation ID for tracing and `X-Request-Id`.
fn new_request_id() -> String {
    format!("{:016x}", fastrand::u64(..))
}

/// Spawns a MuJoCo Python script (trying the optional Tailscale remote GPU worker first
/// when `VIVY_MUJOCO_REMOTE_URL` is configured, falling back to local Python only on
/// transport/connectivity/503/payload-size errors while returning deterministic script,
/// validation, 4xx, and timeout errors immediately), writes `payload` as JSON to stdin,
/// enforces the runner's timeout, and parses the JSON object printed to stdout.
pub async fn run_script(
    runner: &Runner,
    script_rel_path: &str,
    payload: &Value,
) -> anyhow::Result<Value> {
    let req_id = new_request_id();
    let span = info_span!("mujoco.run", %req_id, script = script_rel_path);
    async move {
        if let Some(remote_url) = env_key("VIVY_MUJOCO_REMOTE_URL") {
            let token = env_key("VIVY_MUJOCO_REMOTE_TOKEN");
            match run_script_remote(
                &remote_url,
                token.as_deref(),
                runner.timeout_secs,
                script_rel_path,
                payload,
                &req_id,
            )
            .await
            {
                Ok(result) => return Ok(result),
                Err(RemoteError::Deterministic(err)) => return Err(err),
                Err(RemoteError::FallbackEligible(err)) => {
                    info!(
                        script = script_rel_path,
                        %req_id,
                        "remote MuJoCo worker unavailable ({err:#}); falling back to local runner"
                    );
                }
            }
        }
        run_script_local(runner, script_rel_path, payload).await
    }
    .instrument(span)
    .await
}

#[derive(Serialize)]
struct RemoteRunRequest {
    script: String,
    payload: Value,
    input_files: HashMap<String, String>,
    output_keys: Vec<String>,
    timeout_secs: u64,
}

#[derive(Deserialize)]
struct RemoteRunResponse {
    #[serde(default)]
    ok: Option<bool>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    files: Option<HashMap<String, Option<String>>>,
    #[serde(default)]
    result: Option<Value>,
}

#[derive(Deserialize, Default)]
struct RemoteHealthResponse {
    #[serde(default)]
    renderer: Option<String>,
    #[serde(default)]
    encoder: Option<String>,
    #[serde(default)]
    active: Option<u64>,
    #[serde(default)]
    renders: Option<u64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    uptime_secs: Option<u64>,
    #[serde(default)]
    gpu: Option<String>,
    #[serde(default)]
    queued: Option<u64>,
    #[serde(default)]
    completed: Option<u64>,
    #[serde(default)]
    failed: Option<u64>,
    #[serde(default)]
    timed_out: Option<u64>,
    #[serde(default)]
    rejected: Option<u64>,
    #[serde(default)]
    hot_pool: Option<bool>,
    #[serde(default)]
    draining: Option<bool>,
    #[serde(default)]
    latency_ms: Option<RemoteLatencyStats>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    recent_jobs: Vec<RemoteJobRecord>,
    #[serde(default)]
    hot_pool_stats: Option<RemoteHotPoolStats>,
}

/// Rolling render latency percentiles (milliseconds) reported by the GPU worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RemoteLatencyStats {
    pub p50: u64,
    pub p95: u64,
    pub max: u64,
}

/// Hot-pool slot and respawn snapshot reported by `vivy-worker` 0.2.0+.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RemoteHotPoolStats {
    pub idle: usize,
    pub busy: usize,
    pub spawning: usize,
    pub max_slots: usize,
    pub respawns: u64,
}

/// Summary of one recent render job reported by `vivy-worker` 0.2.0+.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct RemoteJobRecord {
    pub script: String,
    pub ok: bool,
    pub elapsed_ms: u64,
    pub finished_at: String,
}

/// Full parsed `/health` telemetry snapshot for the remote GPU worker (backward-compatible
/// with `0.1.0` workers via `#[serde(default)]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteWorkerStats {
    pub health: RemoteHealth,
    pub version: Option<String>,
    pub commit: Option<String>,
    pub uptime_secs: Option<u64>,
    pub gpu: Option<String>,
    pub active: u64,
    pub queued: u64,
    pub renders: u64,
    pub completed: u64,
    pub failed: u64,
    pub timed_out: u64,
    pub rejected: u64,
    pub hot_pool: Option<bool>,
    pub draining: bool,
    pub latency_ms: Option<RemoteLatencyStats>,
    pub last_error: Option<String>,
    pub recent_jobs: Vec<RemoteJobRecord>,
    pub hot_pool_stats: Option<RemoteHotPoolStats>,
}

#[derive(Serialize)]
struct RenderMjcfPayload<'a> {
    mjcf: &'a str,
    output_mp4: String,
    duration: f64,
    fps: u32,
    width: Option<u32>,
    height: Option<u32>,
    camera: Option<&'a str>,
    initial_velocities: &'a Value,
    controls: &'a Value,
    keyframe_png: String,
    final_keyframe_png: String,
}

async fn build_remote_request_body(
    script_name: &str,
    payload: &Value,
    timeout_secs: u64,
    max_body_bytes: usize,
) -> anyhow::Result<(Vec<u8>, HashMap<String, PathBuf>)> {
    let (remote_payload, input_files, output_paths) =
        pack_remote_payload(payload, max_body_bytes).await?;
    let output_keys: Vec<String> = output_paths.keys().cloned().collect();
    let body = RemoteRunRequest {
        script: script_name.to_string(),
        payload: remote_payload,
        input_files,
        output_keys,
        timeout_secs: timeout_secs.max(1),
    };
    let body_bytes = tokio::task::spawn_blocking(move || serde_json::to_vec(&body))
        .await
        .context("joining remote MuJoCo request serialization")?
        .context("serializing remote MuJoCo request payload")?;
    if body_bytes.len() > max_body_bytes {
        bail!(
            "remote payload too large ({:.1} MB; worker limit {:.1} MB)",
            body_bytes.len() as f64 / (1024.0 * 1024.0),
            max_body_bytes as f64 / (1024.0 * 1024.0),
        );
    }
    Ok((body_bytes, output_paths))
}

#[derive(Debug)]
struct DecodedRemoteFile {
    path: PathBuf,
    key: String,
    bytes: Vec<u8>,
}

fn decode_remote_response(
    resp_bytes: &[u8],
    output_paths: &HashMap<String, PathBuf>,
) -> anyhow::Result<(Vec<DecodedRemoteFile>, Value)> {
    let parsed: RemoteRunResponse =
        serde_json::from_slice(resp_bytes).context("parsing remote worker JSON response")?;
    if parsed.ok != Some(true) {
        let err = parsed.error.as_deref().unwrap_or("remote render failed");
        bail!("{err}");
    }

    let mut decoded_files = Vec::new();
    if let Some(files) = parsed.files.as_ref() {
        for (key, local_path) in output_paths {
            if let Some(Some(b64)) = files.get(key) {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .with_context(|| format!("decoding remote output '{key}'"))?;
                decoded_files.push(DecodedRemoteFile {
                    path: local_path.clone(),
                    key: key.clone(),
                    bytes,
                });
            }
        }
    }

    let result = parsed
        .result
        .ok_or_else(|| anyhow!("remote worker response missing 'result'"))?;
    Ok((decoded_files, result))
}

/// Packs local input/output file paths in `payload`, sends the job to a remote MuJoCo GPU
/// worker over HTTP (e.g. Tailscale), and writes returned base64 output files back to the
/// caller's local paths.
async fn run_script_remote(
    base_url: &str,
    token: Option<&str>,
    timeout_secs: u64,
    script_rel_path: &str,
    payload: &Value,
    req_id: &str,
) -> std::result::Result<Value, RemoteError> {
    let script_name = Path::new(script_rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            RemoteError::Deterministic(anyhow!("invalid script path '{script_rel_path}'"))
        })?;

    let (body_bytes, output_paths) =
        build_remote_request_body(script_name, payload, timeout_secs, MAX_REMOTE_BODY_BYTES)
            .await
            .map_err(RemoteError::FallbackEligible)?;

    let req_timeout = Duration::from_secs(timeout_secs.max(5).saturating_add(15));
    let url = format!("{}/run", base_url.trim_end_matches('/'));
    let mut req = http::internal_client()
        .post(&url)
        .timeout(req_timeout)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("X-Request-Id", req_id)
        .body(body_bytes);
    if let Some(tok) = token.filter(|s| !s.is_empty()) {
        req = req.bearer_auth(tok);
    }

    let sent_at = Instant::now();
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            // A full-request timeout means the remote worker accepted the job and the
            // simulation itself timed out; do not re-run locally. Connect/transport errors
            // (including quick connect timeouts) fall back to local execution.
            if err.is_timeout()
                && !err.is_connect()
                && sent_at.elapsed() >= req_timeout.saturating_sub(Duration::from_secs(1))
            {
                return Err(RemoteError::Deterministic(anyhow!(
                    "remote MuJoCo script '{script_name}' timed out after {}s",
                    req_timeout.as_secs()
                )));
            }
            return Err(RemoteError::FallbackEligible(
                anyhow::Error::new(err).context("connecting to remote worker"),
            ));
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let bytes = http::read_bounded(resp, 64 * 1024)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        let err = anyhow!("remote worker returned HTTP {status}: {}", text.trim());
        if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
            return Err(RemoteError::FallbackEligible(err));
        }
        return Err(RemoteError::Deterministic(err));
    }

    let resp_bytes = http::read_bounded(resp, MAX_REMOTE_BODY_BYTES)
        .await
        .context("reading remote worker response")
        .map_err(RemoteError::FallbackEligible)?;
    let output_paths_for_decode = output_paths.clone();
    let (decoded_files, mut result) = tokio::task::spawn_blocking(move || {
        decode_remote_response(&resp_bytes, &output_paths_for_decode)
    })
    .await
    .context("joining remote worker response decode task")
    .map_err(RemoteError::Deterministic)?
    .map_err(RemoteError::Deterministic)?;

    for file in decoded_files {
        tokio::fs::write(&file.path, file.bytes)
            .await
            .with_context(|| format!("writing remote output '{}'", file.key))
            .map_err(RemoteError::Deterministic)?;
    }

    if let Some(err) = result.get("error").and_then(Value::as_str)
        && result.get("ok").and_then(Value::as_bool) != Some(true)
    {
        warn!(script = script_name, "remote MuJoCo script error: {err}");
        return Err(RemoteError::Deterministic(anyhow!("MuJoCo error: {err}")));
    }
    rewrite_remote_result_paths(&mut result, &output_paths);
    Ok(result)
}

/// Rewrites remote worker file paths in `result` (e.g. Windows `C:\Users\...\out_*.mp4`)
/// back to the caller's local VPS paths where the unpacked output files were written.
fn rewrite_remote_result_paths(result: &mut Value, output_paths: &HashMap<String, PathBuf>) {
    let Some(obj) = result.as_object_mut() else {
        return;
    };
    for (req_key, local_path) in output_paths {
        let local_str = Value::String(local_path.to_string_lossy().into_owned());
        if obj.contains_key(req_key) {
            obj.insert(req_key.clone(), local_str.clone());
        }
        // Scripts return `video_path` for `output_mp4`, `image_path` for `output_png`,
        // and may return `output_path` / `file_path` for `output_file`.
        if req_key == "output_mp4" && obj.contains_key("video_path") {
            obj.insert("video_path".into(), local_str.clone());
        }
        if req_key == "output_png" && obj.contains_key("image_path") {
            obj.insert("image_path".into(), local_str.clone());
        }
        if req_key == "output_file" {
            if obj.contains_key("output_path") {
                obj.insert("output_path".into(), local_str.clone());
            }
            if obj.contains_key("file_path") {
                obj.insert("file_path".into(), local_str);
            }
        }
    }
}

/// Extracts a safe lowercase ASCII extension (with leading dot) from a file path,
/// defaulting to `.bin` if missing or invalid.
fn safe_extension(path: &str) -> String {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::trim)
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric()));
    match ext {
        Some(ext) => format!(".{}", ext.to_ascii_lowercase()),
        None => ".bin".to_string(),
    }
}

/// Extracts local input files (`input_files[*]`) and top-level output paths from a script
/// payload so the job can be shipped over HTTP and unpacked cleanly.
async fn pack_remote_payload(
    payload: &Value,
    max_body_bytes: usize,
) -> anyhow::Result<(Value, HashMap<String, String>, HashMap<String, PathBuf>)> {
    let mut cloned = payload.clone();
    let mut input_files = HashMap::new();
    let mut output_paths = HashMap::new();
    let mut encoded_bytes: usize = 0;

    if let Some(obj) = cloned.as_object_mut() {
        for key in REMOTE_OUTPUT_KEYS {
            if let Some(path_str) = obj.get(key).and_then(Value::as_str)
                && !path_str.trim().is_empty()
            {
                output_paths.insert(key.to_string(), PathBuf::from(path_str));
            }
        }
        if let Some(paths) = obj.get_mut("input_files").and_then(Value::as_array_mut) {
            for (idx, item) in paths.iter_mut().enumerate() {
                if let Some(path_str) = item.as_str().map(str::to_string)
                    && !path_str.trim().is_empty()
                    && Path::new(&path_str).exists()
                {
                    let meta_len = tokio::fs::metadata(&path_str)
                        .await
                        .map(|m| m.len() as usize)
                        .unwrap_or(0);
                    let est_b64 = meta_len.div_ceil(3).saturating_mul(4);
                    if encoded_bytes.saturating_add(est_b64) > max_body_bytes {
                        bail!("remote input files exceed worker payload limit");
                    }
                    let bytes = tokio::fs::read(&path_str)
                        .await
                        .with_context(|| format!("reading remote input file '{path_str}'"))?;
                    let ext = safe_extension(&path_str);
                    let name = format!("in_{idx}{ext}");
                    let b64 = tokio::task::spawn_blocking(move || {
                        base64::engine::general_purpose::STANDARD.encode(&bytes)
                    })
                    .await
                    .context("encoding remote input file")?;
                    encoded_bytes = encoded_bytes.saturating_add(b64.len());
                    if encoded_bytes > max_body_bytes {
                        bail!("remote input files exceed worker payload limit");
                    }
                    input_files.insert(name.clone(), b64);
                    *item = Value::String(format!("@input:{name}"));
                }
            }
        }
    }

    Ok((cloned, input_files, output_paths))
}

/// Live status of the optional Tailscale remote GPU worker (`GET /health`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteHealth {
    /// `VIVY_MUJOCO_REMOTE_URL` is not configured.
    Unconfigured,
    /// Worker responded HTTP 200 and is ready to accept renders.
    Ready {
        renderer: Option<String>,
        encoder: Option<String>,
        active: u64,
        renders: u64,
    },
    /// Worker is intentionally paused (falling back to local VPS).
    Paused,
    /// Worker is bootstrapping or reported a setup error (HTTP 503).
    Unavailable(String),
    /// Worker is unreachable or timed out.
    Offline,
}

impl RemoteHealth {
    /// Concise one-line summary for the Control Panel status card.
    pub fn display_stat(&self) -> String {
        match self {
            RemoteHealth::Unconfigured => "local VPS only".to_string(),
            RemoteHealth::Ready {
                renderer,
                encoder,
                active,
                ..
            } => {
                let backend = match (renderer.as_deref(), encoder.as_deref()) {
                    (Some(r), Some(e)) => format!("{r} · {e}"),
                    (Some(r), None) => r.to_string(),
                    (None, Some(e)) => e.to_string(),
                    (None, None) => "gpu".to_string(),
                };
                if *active > 0 {
                    format!("ready ({backend}, {active} active)")
                } else {
                    format!("ready ({backend})")
                }
            }
            RemoteHealth::Paused => "paused (VPS fallback)".to_string(),
            RemoteHealth::Unavailable(detail) => format!("{detail} (VPS fallback)"),
            RemoteHealth::Offline => "offline (VPS fallback)".to_string(),
        }
    }
}

const HEALTH_TTL_ONLINE: Duration = Duration::from_secs(15);
const HEALTH_BACKOFF_OFFLINE: Duration = Duration::from_secs(30);
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(1200);

struct CachedRemoteHealth {
    base_url: String,
    fetched_at: Instant,
    stats: RemoteWorkerStats,
}

struct HealthCache {
    inner: AsyncMutex<Option<CachedRemoteHealth>>,
}

impl HealthCache {
    const fn new() -> Self {
        Self {
            inner: AsyncMutex::const_new(None),
        }
    }

    async fn get(&self, base_url: &str, fresh: bool) -> RemoteWorkerStats {
        let mut guard = self.inner.lock().await;
        if !fresh
            && let Some(cached) = guard.as_ref()
            && cached.base_url == base_url
        {
            let ttl = match cached.stats.health {
                RemoteHealth::Offline => HEALTH_BACKOFF_OFFLINE,
                _ => HEALTH_TTL_ONLINE,
            };
            if cached.fetched_at.elapsed() < ttl {
                return cached.stats.clone();
            }
        }
        let stats = probe_remote_health_stats(base_url).await;
        *guard = Some(CachedRemoteHealth {
            base_url: base_url.to_string(),
            fetched_at: Instant::now(),
            stats: stats.clone(),
        });
        stats
    }
}

static HEALTH_CACHE: LazyLock<HealthCache> = LazyLock::new(HealthCache::new);

/// Returns cached remote GPU worker health (`15s` TTL online, `30s` backoff offline,
/// singleflight coalesced, `1.2s` probe timeout).
pub async fn remote_health() -> RemoteHealth {
    remote_stats()
        .await
        .map_or(RemoteHealth::Unconfigured, |s| s.health)
}

/// Probes the remote GPU worker `/health` bypassing the TTL cache (e.g. dashboard `🔄 Refresh`)
/// and refreshes `HEALTH_CACHE`.
pub async fn remote_health_fresh() -> RemoteHealth {
    remote_stats_fresh()
        .await
        .map_or(RemoteHealth::Unconfigured, |s| s.health)
}

/// Returns cached enriched [`RemoteWorkerStats`] (`None` when `VIVY_MUJOCO_REMOTE_URL` is unset).
pub async fn remote_stats() -> Option<RemoteWorkerStats> {
    let base_url = env_key("VIVY_MUJOCO_REMOTE_URL")?;
    Some(HEALTH_CACHE.get(&base_url, false).await)
}

/// Probes enriched [`RemoteWorkerStats`] fresh (bypassing `HEALTH_CACHE`, updating cache),
/// returning `None` when `VIVY_MUJOCO_REMOTE_URL` is unset.
pub async fn remote_stats_fresh() -> Option<RemoteWorkerStats> {
    let base_url = env_key("VIVY_MUJOCO_REMOTE_URL")?;
    Some(HEALTH_CACHE.get(&base_url, true).await)
}

#[cfg(test)]
async fn probe_remote_health(base_url: &str) -> RemoteHealth {
    probe_remote_health_stats(base_url).await.health
}

fn offline_worker_stats() -> RemoteWorkerStats {
    RemoteWorkerStats {
        health: RemoteHealth::Offline,
        version: None,
        commit: None,
        uptime_secs: None,
        gpu: None,
        active: 0,
        queued: 0,
        renders: 0,
        completed: 0,
        failed: 0,
        timed_out: 0,
        rejected: 0,
        hot_pool: None,
        draining: false,
        latency_ms: None,
        last_error: None,
        recent_jobs: Vec::new(),
        hot_pool_stats: None,
    }
}

async fn probe_remote_health_stats(base_url: &str) -> RemoteWorkerStats {
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    let resp = match http::internal_client()
        .get(&url)
        .timeout(HEALTH_PROBE_TIMEOUT)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return offline_worker_stats(),
    };

    let status = resp.status();
    let bytes = http::read_bounded(resp, 32 * 1024)
        .await
        .unwrap_or_default();
    let parsed: Option<RemoteHealthResponse> = serde_json::from_slice(&bytes).ok();

    let health = if status.is_success() {
        let (renderer, encoder, active, renders) = match &parsed {
            Some(p) => (
                p.renderer.clone().filter(|s| !s.is_empty()),
                p.encoder.clone().filter(|s| !s.is_empty()),
                p.active.unwrap_or(0),
                p.renders.or(p.completed).unwrap_or(0),
            ),
            None => (None, None, 0, 0),
        };
        RemoteHealth::Ready {
            renderer,
            encoder,
            active,
            renders,
        }
    } else if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
        let state = parsed
            .as_ref()
            .and_then(|p| p.status.as_deref())
            .unwrap_or("");
        if state == "paused" {
            RemoteHealth::Paused
        } else if state == "draining" || parsed.as_ref().is_some_and(|p| p.draining == Some(true)) {
            RemoteHealth::Unavailable("draining".to_string())
        } else if state == "bootstrapping" {
            RemoteHealth::Unavailable("bootstrapping".to_string())
        } else if !state.is_empty() {
            RemoteHealth::Unavailable(state.to_string())
        } else {
            RemoteHealth::Unavailable("unavailable".to_string())
        }
    } else {
        return offline_worker_stats();
    };

    match parsed {
        Some(p) => {
            let renders = p.renders.or(p.completed).unwrap_or(0);
            let completed = p.completed.unwrap_or(renders);
            let draining = p
                .draining
                .unwrap_or_else(|| p.status.as_deref() == Some("draining"));
            RemoteWorkerStats {
                health,
                version: p.version.filter(|s| !s.is_empty()),
                commit: p.commit.filter(|s| !s.is_empty()),
                uptime_secs: p.uptime_secs,
                gpu: p.gpu.filter(|s| !s.is_empty()),
                active: p.active.unwrap_or(0),
                queued: p.queued.unwrap_or(0),
                renders,
                completed,
                failed: p.failed.unwrap_or(0),
                timed_out: p.timed_out.unwrap_or(0),
                rejected: p.rejected.unwrap_or(0),
                hot_pool: p.hot_pool,
                draining,
                latency_ms: p.latency_ms,
                last_error: p.last_error.filter(|s| !s.is_empty()),
                recent_jobs: p.recent_jobs,
                hot_pool_stats: p.hot_pool_stats,
            }
        }
        None => {
            let mut base = offline_worker_stats();
            base.health = health;
            base
        }
    }
}

#[cfg(unix)]
fn kill_process_group(pgid: u32) {
    unsafe extern "C" {
        fn killpg(pgrp: i32, sig: i32) -> i32;
    }
    if let Ok(pgrp) = i32::try_from(pgid)
        && pgrp > 0
    {
        const SIGKILL: i32 = 9;
        // SAFETY: `pgrp` is a valid positive process group ID created via `process_group(0)`
        // for a child process owned by this runner.
        unsafe {
            let _ = killpg(pgrp, SIGKILL);
        }
    }
}

/// RAII guard that kills a child's Unix process group on drop (timeout or cancellation)
/// so grandchild processes like `ffmpeg` are never orphaned.
struct ProcessGroupGuard {
    #[cfg(unix)]
    pgid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(#[allow(unused_variables)] pgid: Option<u32>) -> Self {
        Self {
            #[cfg(unix)]
            pgid,
        }
    }

    fn kill_now(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            kill_process_group(pgid);
        }
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Reads up to `max_bytes` from an async stream, discarding any further bytes so the child
/// never deadlocks on a full pipe and memory usage stays strictly bounded.
async fn read_stream_capped<R: AsyncRead + Unpin>(
    stream: Option<R>,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let Some(mut reader) = stream else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining > 0 {
            out.extend_from_slice(&chunk[..n.min(remaining)]);
        }
    }
    Ok(out)
}

async fn run_script_local(
    runner: &Runner,
    script_rel_path: &str,
    payload: &Value,
) -> anyhow::Result<Value> {
    let _turn = RUNS.acquire().await.context("waiting for MuJoCo slot")?;
    let script_path = resolve_script_path(script_rel_path);
    let stdin_bytes = serde_json::to_vec(payload).context("serializing MuJoCo request")?;

    let mut command = Command::new(&runner.python);
    command
        .arg(&script_path)
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().with_context(|| {
        format!(
            "starting MuJoCo Python runner '{}' for '{}'",
            runner.python,
            script_path.display()
        )
    })?;
    let mut pg_guard = ProcessGroupGuard::new(child.id());

    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let timeout = Duration::from_secs(runner.timeout_secs.max(1));

    // Write stdin concurrently with reading stdout/stderr inside the timeout so a script
    // printing >64 KiB before consuming stdin can never deadlock the pipe buffers or leak
    // a `RUNS` semaphore permit, and an early exit still surfaces stderr instead of BrokenPipe.
    let write_stdin = async move {
        if let Some(mut stdin) = stdin_pipe
            && let Err(err) = stdin.write_all(&stdin_bytes).await
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(err);
        }
        // Dropping `stdin` closes the pipe so Python sees EOF.
        Ok(())
    };

    let waited = tokio::time::timeout(timeout, async {
        let (stdin_res, stdout_res, stderr_res, status_res) = tokio::join!(
            write_stdin,
            read_stream_capped(stdout_pipe, MAX_LOCAL_OUTPUT_BYTES),
            read_stream_capped(stderr_pipe, MAX_LOCAL_OUTPUT_BYTES),
            child.wait(),
        );
        let stdout = stdout_res?;
        let stderr = stderr_res?;
        let status = status_res?;
        if status.success() {
            stdin_res?;
        }
        Ok::<_, std::io::Error>((stdout, stderr, status))
    })
    .await;

    let (stdout_bytes, stderr_bytes, status) = match waited {
        Ok(res) => {
            pg_guard.disarm();
            res.context("waiting for MuJoCo script")?
        }
        Err(_) => {
            pg_guard.kill_now();
            let _ = child.kill().await;
            let _ = child.wait().await;
            bail!(
                "MuJoCo script '{}' timed out after {}s",
                script_rel_path,
                timeout.as_secs()
            );
        }
    };

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);

    // Prefer the structured JSON error printed to stdout when available.
    if let Ok(parsed) = serde_json::from_str::<Value>(stdout.trim()) {
        if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(parsed);
        }
        if let Some(err) = parsed.get("error").and_then(Value::as_str) {
            bail!("MuJoCo error: {err}");
        }
    }

    if !status.success() {
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(
                "MuJoCo script '{}' exited with status {}",
                script_rel_path,
                status
            );
        }
        bail!("MuJoCo script '{}' failed: {detail}", script_rel_path);
    }

    bail!(
        "MuJoCo script '{}' returned invalid JSON: {}",
        script_rel_path,
        stdout.trim()
    )
}

/// Parameters for [`render_mjcf`].
pub struct RenderRequest<'a> {
    pub xml: &'a str,
    pub duration: f64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub camera: Option<&'a str>,
    pub initial_velocities: &'a Value,
    pub controls: &'a Value,
    /// Maximum rendered MP4 size in bytes (typically `ctx.upload_limit(guild)`).
    pub max_video_bytes: usize,
}

/// Rendered simulation output: the H.264 MP4 bytes plus mid-action and final keyframe PNGs.
pub struct RenderResult {
    pub mp4: Vec<u8>,
    pub keyframes: Vec<Vec<u8>>,
    pub width: u32,
    pub height: u32,
}

/// Validates `req.xml`, renders a headless MuJoCo simulation to a temporary MP4 file (plus
/// mid-action and final keyframe PNGs), checks the Discord upload size cap, and returns
/// the rendered video and keyframes.
pub async fn render_mjcf(runner: &Runner, req: &RenderRequest<'_>) -> anyhow::Result<RenderResult> {
    validate_mjcf(req.xml).map_err(|err| anyhow!(err))?;

    let dir = tempfile::tempdir().context("creating temporary folder for MuJoCo render")?;
    let output_mp4 = dir.path().join("simulation.mp4");
    let mid_png = dir.path().join("mid.png");
    let final_png = dir.path().join("final.png");

    let payload = serde_json::to_value(RenderMjcfPayload {
        mjcf: req.xml,
        output_mp4: output_mp4.to_string_lossy().into_owned(),
        duration: req.duration,
        fps: DEFAULT_FPS,
        width: req.width,
        height: req.height,
        camera: req.camera,
        initial_velocities: req.initial_velocities,
        controls: req.controls,
        keyframe_png: mid_png.to_string_lossy().into_owned(),
        final_keyframe_png: final_png.to_string_lossy().into_owned(),
    })
    .context("serializing MuJoCo render payload")?;

    let res = run_script(runner, RENDER_SCRIPT, &payload).await?;
    let width = res
        .get("width")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or(req.width)
        .unwrap_or(640);
    let height = res
        .get("height")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .or(req.height)
        .unwrap_or(480);

    let mp4 = tokio::fs::read(&output_mp4)
        .await
        .context("reading rendered MuJoCo MP4")?;

    if mp4.is_empty() {
        bail!("rendered MP4 is empty");
    }
    let max_video_bytes = if req.max_video_bytes == 0 {
        DEFAULT_MAX_VIDEO_BYTES
    } else {
        req.max_video_bytes
    };
    if mp4.len() > max_video_bytes {
        bail!(
            "rendered MP4 is too large for Discord ({:.1} MB; maximum is {:.0} MB). Try shorter duration or smaller dimensions.",
            mp4.len() as f64 / (1024.0 * 1024.0),
            max_video_bytes as f64 / (1024.0 * 1024.0),
        );
    }

    let mut keyframes = Vec::new();
    for path in [&mid_png, &final_png] {
        if let Ok(png) = tokio::fs::read(path).await
            && !png.is_empty()
        {
            keyframes.push(png);
        }
    }

    Ok(RenderResult {
        mp4,
        keyframes,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const VALID_XML: &str = r#"
    <mujoco model="box_drop">
      <worldbody>
        <light pos="0 0 3" dir="0 0 -1"/>
        <geom type="plane" size="2 2 0.1" rgba="0.8 0.8 0.8 1"/>
        <body name="box" pos="0 0 1">
          <freejoint/>
          <geom type="box" size="0.1 0.1 0.1" rgba="0.9 0.2 0.2 1"/>
        </body>
      </worldbody>
    </mujoco>
    "#;

    #[test]
    fn valid_mjcf_passes() {
        assert!(validate_mjcf(VALID_XML).is_ok());
    }

    #[test]
    fn rejects_empty_or_non_mujoco_xml() {
        assert!(validate_mjcf("").is_err());
        assert!(validate_mjcf("   \n  ").is_err());
        assert!(validate_mjcf("<worldbody/>").is_err());
    }

    #[test]
    fn rejects_include_elements() {
        let cases = [
            r#"<mujoco><include file="/etc/passwd"/></mujoco>"#,
            r#"<mujoco><INCLUDE something="1"/></mujoco>"#,
            r#"<mujoco><  include /></mujoco>"#,
        ];
        for xml in cases {
            let err = validate_mjcf(xml).unwrap_err();
            assert!(err.contains("include"), "unexpected error for {xml}: {err}");
        }
    }

    #[test]
    fn rejects_file_and_asset_dir_attributes() {
        let cases = [
            (
                r#"<mujoco><asset><mesh file="/etc/passwd"/></asset></mujoco>"#,
                "file",
            ),
            (
                r#"<mujoco><asset><mesh FILE = "a.stl"/></asset></mujoco>"#,
                "file",
            ),
            (
                r#"<mujoco><asset><texture type="cube" filefront="/etc/passwd"/></asset></mujoco>"#,
                "filefront",
            ),
            (
                r#"<mujoco><asset><texture type="cube" fileback="/etc/passwd"/></asset></mujoco>"#,
                "fileback",
            ),
            (
                r#"<mujoco><asset><texture type="cube" fileleft="/etc/passwd"/></asset></mujoco>"#,
                "fileleft",
            ),
            (
                r#"<mujoco><asset><texture type="cube" fileright="/etc/passwd"/></asset></mujoco>"#,
                "fileright",
            ),
            (
                r#"<mujoco><asset><texture type="cube" fileup="/etc/passwd"/></asset></mujoco>"#,
                "fileup",
            ),
            (
                r#"<mujoco><asset><texture type="cube" filedown="/etc/passwd"/></asset></mujoco>"#,
                "filedown",
            ),
            (
                r#"<mujoco><asset><texture type="cube" filegrid="/etc/passwd"/></asset></mujoco>"#,
                "filegrid",
            ),
            (
                r#"<mujoco><compiler meshdir="/tmp"/></compiler></mujoco>"#,
                "meshdir",
            ),
            (
                r#"<mujoco><compiler texturedir = "/tmp"/></mujoco>"#,
                "texturedir",
            ),
            (
                r#"<mujoco><compiler assetdir="/tmp"/></mujoco>"#,
                "assetdir",
            ),
            (
                r#"<mujoco><asset><mesh content_type="model/stl"/></asset></mujoco>"#,
                "content_type",
            ),
        ];
        for (xml, expected) in cases {
            let err = validate_mjcf(xml).unwrap_err();
            assert!(
                err.contains(expected),
                "expected '{expected}' in error for {xml}, got: {err}"
            );
        }
    }

    #[test]
    fn rejects_plugin_and_extension_elements() {
        for (xml, expected) in [
            (
                r#"<mujoco><extension><plugin plugin="mujoco.elasticity.cable"/></extension></mujoco>"#,
                "plugin",
            ),
            (
                r#"<mujoco><EXTENSION><foo/></EXTENSION></mujoco>"#,
                "extension",
            ),
            (r#"<mujoco><  plugin name="p"/></mujoco>"#, "plugin"),
        ] {
            let err = validate_mjcf(xml).unwrap_err();
            assert!(
                err.contains(expected),
                "expected '{expected}' in error for {xml}, got: {err}"
            );
        }
    }

    #[test]
    fn allows_harmless_substrings_like_profile() {
        let xml = r#"<mujoco model="profile_test"><worldbody><geom name="profile" type="sphere" size="0.1"/></worldbody></mujoco>"#;
        assert!(validate_mjcf(xml).is_ok());
    }

    #[test]
    fn rejects_doctype_and_entity() {
        let xml = r#"<!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><mujoco/>"#;
        assert!(validate_mjcf(xml).is_err());
    }

    #[test]
    fn rejects_oversized_xml() {
        let padding = " ".repeat(MAX_MJCF_BYTES + 1);
        let xml = format!("<mujoco>{padding}</mujoco>");
        let err = validate_mjcf(&xml).unwrap_err();
        assert!(err.contains("too large"), "unexpected error: {err}");
    }

    #[test]
    fn rewrites_windows_remote_paths_to_local_vps_paths() {
        let mut result = json!({
            "ok": true,
            "video_path": r"C:\Users\cherry\AppData\Local\Temp\out_output_mp4.mp4",
            "preview_png": r"C:\Users\cherry\AppData\Local\Temp\out_preview_png.png",
            "image_path": r"C:\Users\cherry\AppData\Local\Temp\out_output_png.png",
            "output_file": r"C:\Users\cherry\AppData\Local\Temp\out_output_file.gif",
            "output_path": r"C:\Users\cherry\AppData\Local\Temp\out_output_file.gif",
        });
        let output_paths = HashMap::from([
            ("output_mp4".into(), PathBuf::from("/tmp/vps/out.mp4")),
            ("preview_png".into(), PathBuf::from("/tmp/vps/preview.png")),
            ("output_png".into(), PathBuf::from("/tmp/vps/image.png")),
            ("output_file".into(), PathBuf::from("/tmp/vps/clip.gif")),
        ]);
        rewrite_remote_result_paths(&mut result, &output_paths);
        assert_eq!(result["video_path"], "/tmp/vps/out.mp4");
        assert_eq!(result["preview_png"], "/tmp/vps/preview.png");
        assert_eq!(result["image_path"], "/tmp/vps/image.png");
        assert_eq!(result["output_file"], "/tmp/vps/clip.gif");
        assert_eq!(result["output_path"], "/tmp/vps/clip.gif");
    }

    #[tokio::test]
    async fn packs_input_files_preserving_extensions_and_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("photo.JPG");
        let clip = dir.path().join("sample.mp4");
        tokio::fs::write(&img, b"fake-jpg-bytes").await.unwrap();
        tokio::fs::write(&clip, b"fake-mp4-bytes").await.unwrap();

        let out_gif = dir.path().join("result.gif");
        let preview = dir.path().join("preview.png");
        let payload = json!({
            "op": "video_to_gif",
            "input_files": [img.to_string_lossy(), clip.to_string_lossy()],
            "output_file": out_gif.to_string_lossy(),
            "preview_png": preview.to_string_lossy(),
        });

        let (packed, inputs, outputs) = pack_remote_payload(&payload, MAX_REMOTE_BODY_BYTES)
            .await
            .unwrap();
        assert_eq!(
            packed["input_files"],
            json!(["@input:in_0.jpg", "@input:in_1.mp4"])
        );
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&inputs["in_0.jpg"])
                .unwrap(),
            b"fake-jpg-bytes"
        );
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&inputs["in_1.mp4"])
                .unwrap(),
            b"fake-mp4-bytes"
        );
        assert_eq!(outputs.get("output_file"), Some(&out_gif));
        assert_eq!(outputs.get("preview_png"), Some(&preview));
    }

    #[tokio::test]
    async fn oversized_remote_payload_is_rejected_before_http_upload() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.bin");
        tokio::fs::write(&big, vec![0xAB; 2048]).await.unwrap();
        let out_png = dir.path().join("out.png");
        let payload = json!({
            "op": "edit_image",
            "input_files": [big.to_string_lossy()],
            "output_file": out_png.to_string_lossy(),
        });

        // With a tight cap (1024 bytes), packing fails cleanly so run_script falls back locally.
        let err = build_remote_request_body("media_studio.py", &payload, 60, 1024)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("limit"),
            "expected payload limit error, got: {err:#}"
        );

        // With a generous cap, building succeeds and forwards timeout_secs in JSON.
        let (bytes, outputs) =
            build_remote_request_body("media_studio.py", &payload, 42, 16 * 1024)
                .await
                .unwrap();
        assert!(bytes.len() <= 16 * 1024);
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["timeout_secs"], json!(42));
        assert_eq!(outputs.get("output_file"), Some(&out_png));
    }

    #[tokio::test]
    async fn remote_error_classification_distinguishes_503_from_4xx_504_and_script_errors() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        async fn serve_status(status_line: &str, body: &str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let status = status_line.to_string();
            let payload = body.to_string();
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            format!("http://{addr}")
        }

        // HTTP 503 (paused / bootstrapping) -> FallbackEligible
        let url_503 = serve_status(
            "503 Service Unavailable",
            r#"{"ok":false,"error":"paused"}"#,
        )
        .await;
        let res = run_script_remote(
            &url_503,
            None,
            10,
            "mujoco_render.py",
            &json!({}),
            "req0001",
        )
        .await;
        assert!(matches!(res, Err(RemoteError::FallbackEligible(_))));

        // HTTP 400 (validation error) -> Deterministic (no local retry)
        let url_400 = serve_status("400 Bad Request", r#"{"ok":false,"error":"bad script"}"#).await;
        let res = run_script_remote(
            &url_400,
            None,
            10,
            "mujoco_render.py",
            &json!({}),
            "req0002",
        )
        .await;
        assert!(matches!(res, Err(RemoteError::Deterministic(_))));

        // HTTP 504 (script timeout on remote worker) -> Deterministic (no local retry)
        let url_504 =
            serve_status("504 Gateway Timeout", r#"{"ok":false,"error":"timed out"}"#).await;
        let res = run_script_remote(
            &url_504,
            None,
            10,
            "mujoco_render.py",
            &json!({}),
            "req0003",
        )
        .await;
        assert!(matches!(res, Err(RemoteError::Deterministic(_))));

        // HTTP 200 with ok=false (script error) -> Deterministic (no local retry)
        let url_err = serve_status("200 OK", r#"{"ok":false,"error":"bad mjcf"}"#).await;
        let res = run_script_remote(
            &url_err,
            None,
            10,
            "mujoco_render.py",
            &json!({}),
            "req0004",
        )
        .await;
        assert!(matches!(res, Err(RemoteError::Deterministic(_))));

        // Unreachable TCP port -> FallbackEligible
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let url_down = format!("http://127.0.0.1:{closed_port}");
        let res = run_script_remote(
            &url_down,
            None,
            10,
            "mujoco_render.py",
            &json!({}),
            "req0005",
        )
        .await;
        assert!(matches!(res, Err(RemoteError::FallbackEligible(_))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_runner_kills_process_group_on_timeout_and_caps_output() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = dir.path().join("hang.py");
        let py_src = format!(
            "import subprocess, sys, time\n\
             p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n\
             open({:?}, 'w').write(str(p.pid))\n\
             time.sleep(60)\n",
            pid_file.to_string_lossy()
        );
        tokio::fs::write(&script, py_src).await.unwrap();

        let runner = Runner {
            python: "python3".to_string(),
            timeout_secs: 1,
        };
        let err = run_script_local(&runner, &script.to_string_lossy(), &json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");

        if let Ok(raw_pid) = tokio::fs::read_to_string(&pid_file).await
            && let Ok(pid) = raw_pid.trim().parse::<i32>()
        {
            // Give the OS a brief moment to reap the SIGKILLed grandchild.
            tokio::time::sleep(Duration::from_millis(100)).await;
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            // `kill(pid, 0)` returns -1 (ESRCH) once the grandchild is gone.
            let alive = unsafe { kill(pid, 0) } == 0;
            assert!(!alive, "grandchild process {pid} survived timeout!");
        }

        // Verify read_stream_capped bounds memory without erroring on oversized output.
        let big = vec![b'z'; 4096];
        let capped = read_stream_capped(Some(std::io::Cursor::new(big)), 128)
            .await
            .unwrap();
        assert_eq!(capped.len(), 128);
    }

    #[tokio::test]
    async fn probe_remote_health_parses_ready_paused_bootstrapping_and_offline() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        async fn serve(status_line: &str, body: &str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let status = status_line.to_string();
            let payload = body.to_string();
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            format!("http://{addr}")
        }

        let url_ready = serve(
            "200 OK",
            r#"{"ok":true,"status":"ready","renderer":"filament","encoder":"h264_amf","active":1,"renders":5}"#,
        )
        .await;
        let ready = probe_remote_health(&url_ready).await;
        assert_eq!(
            ready,
            RemoteHealth::Ready {
                renderer: Some("filament".into()),
                encoder: Some("h264_amf".into()),
                active: 1,
                renders: 5,
            }
        );
        assert_eq!(
            ready.display_stat(),
            "ready (filament · h264_amf, 1 active)"
        );

        let url_paused = serve(
            "503 Service Unavailable",
            r#"{"ok":false,"status":"paused"}"#,
        )
        .await;
        let paused = probe_remote_health(&url_paused).await;
        assert_eq!(paused, RemoteHealth::Paused);
        assert_eq!(paused.display_stat(), "paused (VPS fallback)");

        let url_boot = serve(
            "503 Service Unavailable",
            r#"{"ok":false,"status":"bootstrapping","detail":"Downloading uv"}"#,
        )
        .await;
        let boot = probe_remote_health(&url_boot).await;
        assert_eq!(boot, RemoteHealth::Unavailable("bootstrapping".into()));
        assert_eq!(boot.display_stat(), "bootstrapping (VPS fallback)");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let offline = probe_remote_health(&format!("http://127.0.0.1:{closed_port}")).await;
        assert_eq!(offline, RemoteHealth::Offline);
        assert_eq!(offline.display_stat(), "offline (VPS fallback)");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_runner_avoids_stdin_stdout_pipe_deadlock_and_captures_early_stderr() {
        let tmp = tempfile::tempdir().unwrap();

        // Script 1: writes >100 KiB to stdout BEFORE reading a 150 KiB JSON stdin payload.
        // Without concurrent stdin/stdout draining inside `tokio::join!`, this deadlocks the 64 KiB pipe buffer.
        let script_pipe = tmp.path().join("pipe_test.sh");
        std::fs::write(
            &script_pipe,
            "#!/bin/sh\nprintf '%0*d' 100000 0 >/dev/null\ncat >/dev/null\nprintf '{\"ok\":true,\"echo\":1}\\n'\n",
        )
        .unwrap();
        let runner = Runner::from_config(Some("/bin/sh"), 5);
        let big_payload = serde_json::json!({ "blob": "x".repeat(150_000) });
        let out = run_script_local(&runner, script_pipe.to_str().unwrap(), &big_payload)
            .await
            .expect("concurrent stdin/stdout drain must not deadlock");
        assert_eq!(out["ok"], serde_json::json!(true));

        // Script 2: exits immediately with stderr before reading stdin; must surface stderr, not BrokenPipe.
        let script_err = tmp.path().join("early_err.sh");
        std::fs::write(
            &script_err,
            "#!/bin/sh\necho 'ImportError: missing mujoco' >&2\nexit 1\n",
        )
        .unwrap();
        let err = run_script_local(&runner, script_err.to_str().unwrap(), &big_payload)
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("ImportError: missing mujoco"),
            "expected stderr error to surface instead of BrokenPipe, got: {msg}"
        );
    }

    #[test]
    fn decode_remote_response_decodes_outputs_and_reports_errors() {
        let out_mp4 = PathBuf::from("/tmp/out.mp4");
        let output_paths = HashMap::from([("output_mp4".to_string(), out_mp4.clone())]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"mp4-bytes");
        let ok_json = serde_json::to_vec(&json!({
            "ok": true,
            "files": { "output_mp4": b64, "ignored": null },
            "result": { "ok": true, "video_path": "C:\\temp\\out.mp4" }
        }))
        .unwrap();

        let (files, result) = decode_remote_response(&ok_json, &output_paths).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, out_mp4);
        assert_eq!(files[0].key, "output_mp4");
        assert_eq!(files[0].bytes, b"mp4-bytes");
        assert_eq!(result["ok"], json!(true));

        let err_json = br#"{"ok":false,"error":"bad input"}"#;
        let err = decode_remote_response(err_json, &output_paths).unwrap_err();
        assert!(err.to_string().contains("bad input"), "{err}");

        let bad_b64 =
            br#"{"ok":true,"files":{"output_mp4":"!!!not-base64!!!"},"result":{"ok":true}}"#;
        let err = decode_remote_response(bad_b64, &output_paths).unwrap_err();
        assert!(err.to_string().contains("decoding remote output"), "{err}");
    }

    #[tokio::test]
    async fn probe_remote_health_stats_supports_0_1_0_0_2_0_and_draining() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        async fn serve(status_line: &str, body: &str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let status = status_line.to_string();
            let payload = body.to_string();
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
            format!("http://{addr}")
        }

        // 0.1.0 minimal /health JSON
        let url_v1 = serve(
            "200 OK",
            r#"{"ok":true,"status":"ready","renderer":"filament","encoder":"libx264","active":0,"renders":12}"#,
        )
        .await;
        let s1 = probe_remote_health_stats(&url_v1).await;
        assert_eq!(
            s1.health,
            RemoteHealth::Ready {
                renderer: Some("filament".into()),
                encoder: Some("libx264".into()),
                active: 0,
                renders: 12,
            }
        );
        assert_eq!(s1.version, None);
        assert_eq!(s1.completed, 12);
        assert_eq!(s1.latency_ms, None);

        // 0.2.0 enriched /health JSON (including duplicate "queue"/"queued" & "renders"/"completed")
        let url_v2 = serve(
            "200 OK",
            r#"{
                "ok":true,"status":"ready","version":"0.2.0","commit":"abc1234","uptime_secs":3605,
                "gpu":"NVIDIA GeForce RTX 4080","renderer":"filament","encoder":"h264_nvenc",
                "active":1,"queue":1,"queued":1,"renders":42,"completed":42,"failed":2,"timed_out":1,"rejected":3,
                "hot_pool":true,"latency_ms":{"p50":850,"p95":1420,"max":2100},
                "last_error":null,
                "recent_jobs":[{"script":"mujoco_render.py","ok":true,"elapsed_ms":850,"finished_at":"12:00:00"}],
                "hot_pool_stats":{"idle":1,"busy":1,"spawning":0,"max_slots":2,"respawns":1}
            }"#,
        )
        .await;
        let s2 = probe_remote_health_stats(&url_v2).await;
        assert_eq!(s2.version.as_deref(), Some("0.2.0"));
        assert_eq!(s2.commit.as_deref(), Some("abc1234"));
        assert_eq!(s2.gpu.as_deref(), Some("NVIDIA GeForce RTX 4080"));
        assert_eq!(s2.uptime_secs, Some(3605));
        assert_eq!(s2.queued, 1);
        assert_eq!(s2.completed, 42);
        assert_eq!(s2.failed, 2);
        assert_eq!(s2.timed_out, 1);
        assert_eq!(s2.rejected, 3);
        assert_eq!(s2.hot_pool, Some(true));
        assert_eq!(
            s2.latency_ms,
            Some(RemoteLatencyStats {
                p50: 850,
                p95: 1420,
                max: 2100
            })
        );
        assert_eq!(
            s2.hot_pool_stats,
            Some(RemoteHotPoolStats {
                idle: 1,
                busy: 1,
                spawning: 0,
                max_slots: 2,
                respawns: 1
            })
        );
        assert_eq!(s2.recent_jobs.len(), 1);

        // 0.2.0 draining -> Unavailable("draining")
        let url_drain = serve(
            "503 Service Unavailable",
            r#"{"ok":false,"status":"draining","draining":true,"active":1}"#,
        )
        .await;
        let sd = probe_remote_health_stats(&url_drain).await;
        assert_eq!(sd.health, RemoteHealth::Unavailable("draining".into()));
        assert!(sd.draining);
        assert_eq!(sd.health.display_stat(), "draining (VPS fallback)");
    }

    #[tokio::test]
    async fn health_cache_singleflight_ttl_backoff_and_fresh_refresh() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits_srv = Arc::clone(&hits);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let n = hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let body = format!(
                        r#"{{"ok":true,"status":"ready","renderer":"filament","encoder":"h264_nvenc","active":0,"renders":{n}}}"#
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cache = HealthCache::new();
        let url = format!("http://{addr}");

        // 4 concurrent callers share one probe (singleflight) and subsequent cached call hits 0 extra times.
        let (a, b, c, d) = tokio::join!(
            cache.get(&url, false),
            cache.get(&url, false),
            cache.get(&url, false),
            cache.get(&url, false),
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(a.renders, 1);
        assert_eq!(b.renders, 1);
        assert_eq!(c.renders, 1);
        assert_eq!(d.renders, 1);

        let cached = cache.get(&url, false).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(cached.renders, 1);

        // Fresh bypasses TTL and updates cache.
        let fresh = cache.get(&url, true).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(fresh.renders, 2);

        // Offline backoff caches Offline without re-dialing immediately.
        let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_url = format!("http://{}", closed_listener.local_addr().unwrap());
        drop(closed_listener);
        let offline1 = cache.get(&closed_url, false).await;
        assert_eq!(offline1.health, RemoteHealth::Offline);
        let offline2 = cache.get(&closed_url, false).await;
        assert_eq!(offline2.health, RemoteHealth::Offline);
    }

    #[tokio::test]
    async fn run_script_remote_sends_x_request_id_header() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"ok":true,"files":{},"result":{"ok":true}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            req_text
        });

        let url = format!("http://{addr}");
        let res = run_script_remote(
            &url,
            None,
            10,
            "mujoco_render.py",
            &json!({}),
            "0123456789abcdef",
        )
        .await
        .unwrap();
        assert_eq!(res["ok"], json!(true));
        let raw_req = srv.await.unwrap().to_ascii_lowercase();
        assert!(
            raw_req.contains("x-request-id: 0123456789abcdef"),
            "missing X-Request-Id header in:\n{raw_req}"
        );
    }
}
