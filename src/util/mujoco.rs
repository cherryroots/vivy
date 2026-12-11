//! Shared headless MuJoCo runner: validates MJCF XML, invokes Python simulation scripts
//! with a JSON stdin/stdout protocol, and returns rendered MP4 videos.
//!
//! Nothing here knows about a specific feature, so both chat tools (like `simulate_physics`)
//! and games can share the same runner.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use crate::util::env_key;

/// Maximum MJCF XML size in bytes (64 KB).
pub const MAX_MJCF_BYTES: usize = 64 * 1024;

/// Maximum rendered MP4 size in bytes (10 MB, Discord's standard upload cap).
pub const MAX_VIDEO_BYTES: usize = 10 * 1024 * 1024;

/// Default script timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Fast connect timeout for optional Tailscale remote GPU worker before falling back to local VPS.
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);

/// Maximum serialized HTTP JSON body sent to the remote GPU worker (safely under the worker's
/// 280 MB `MAX_BODY_BYTES` limit). Larger jobs skip remote upload and run locally instead.
const MAX_REMOTE_BODY_BYTES: usize = 275 * 1024 * 1024;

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
/// Rejects oversized XML, external file references (`<include>`, `file=`, `meshdir`,
/// `texturedir`, `assetdir`, `content_type`), and XML entity declarations so model-written
/// MJCF can never read arbitrary files from the server.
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

    if contains_tag(&lower, "include") {
        return Err("MJCF XML must not use <include> elements".to_string());
    }

    for attr in ["file", "meshdir", "texturedir", "assetdir", "content_type"] {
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

/// Spawns a MuJoCo Python script (trying the optional Tailscale remote GPU worker first
/// when `VIVY_MUJOCO_REMOTE_URL` is configured, falling back seamlessly to local Python if
/// the remote worker is offline, paused, or errors), writes `payload` as JSON to stdin,
/// enforces the runner's timeout, and parses the JSON object printed to stdout.
pub async fn run_script(
    runner: &Runner,
    script_rel_path: &str,
    payload: &Value,
) -> anyhow::Result<Value> {
    if let Some(remote_url) = env_key("VIVY_MUJOCO_REMOTE_URL") {
        let token = env_key("VIVY_MUJOCO_REMOTE_TOKEN");
        match run_script_remote(
            &remote_url,
            token.as_deref(),
            runner.timeout_secs,
            script_rel_path,
            payload,
        )
        .await
        {
            Ok(result) => return Ok(result),
            Err(err) => {
                info!(
                    script = script_rel_path,
                    "remote MuJoCo worker unavailable ({err:#}); falling back to local runner"
                );
            }
        }
    }
    run_script_local(runner, script_rel_path, payload).await
}

async fn build_remote_request_body(
    script_name: &str,
    payload: &Value,
    max_body_bytes: usize,
) -> anyhow::Result<(Vec<u8>, HashMap<String, PathBuf>)> {
    let (remote_payload, input_files, output_paths) =
        pack_remote_payload(payload, max_body_bytes).await?;
    let output_keys: Vec<&String> = output_paths.keys().collect();
    let body = json!({
        "script": script_name,
        "payload": remote_payload,
        "input_files": input_files,
        "output_keys": output_keys,
    });
    let body_bytes =
        serde_json::to_vec(&body).context("serializing remote MuJoCo request payload")?;
    if body_bytes.len() > max_body_bytes {
        bail!(
            "remote payload too large ({:.1} MB; worker limit {:.1} MB)",
            body_bytes.len() as f64 / (1024.0 * 1024.0),
            max_body_bytes as f64 / (1024.0 * 1024.0),
        );
    }
    Ok((body_bytes, output_paths))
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
) -> anyhow::Result<Value> {
    let script_name = Path::new(script_rel_path)
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid script path '{script_rel_path}'"))?;

    let (body_bytes, output_paths) =
        build_remote_request_body(script_name, payload, MAX_REMOTE_BODY_BYTES).await?;

    let client = reqwest::Client::builder()
        .connect_timeout(REMOTE_CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(timeout_secs.max(5)))
        .build()
        .context("building remote MuJoCo HTTP client")?;

    let url = format!("{}/run", base_url.trim_end_matches('/'));
    let mut req = client
        .post(&url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body_bytes);
    if let Some(tok) = token.filter(|s| !s.is_empty()) {
        req = req.bearer_auth(tok);
    }

    let resp = req.send().await.context("connecting to remote worker")?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("remote worker returned HTTP {status}: {}", text.trim());
    }

    let parsed: Value = resp
        .json()
        .await
        .context("parsing remote worker JSON response")?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("remote render failed");
        bail!("{err}");
    }

    if let Some(files) = parsed.get("files").and_then(Value::as_object) {
        for (key, local_path) in &output_paths {
            if let Some(b64) = files.get(key).and_then(Value::as_str) {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .with_context(|| format!("decoding remote output '{key}'"))?;
                tokio::fs::write(local_path, bytes)
                    .await
                    .with_context(|| format!("writing remote output '{key}'"))?;
            }
        }
    }

    let mut result = parsed
        .get("result")
        .cloned()
        .ok_or_else(|| anyhow!("remote worker response missing 'result'"))?;
    if let Some(err) = result.get("error").and_then(Value::as_str)
        && result.get("ok").and_then(Value::as_bool) != Some(true)
    {
        warn!(script = script_name, "remote MuJoCo script error: {err}");
        bail!("MuJoCo error: {err}");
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

/// Extracts local input files (`input_files[*]`, `fighters[*].avatar_png`) and top-level
/// output paths from a script payload so the job can be shipped over HTTP and unpacked cleanly.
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
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    encoded_bytes = encoded_bytes.saturating_add(b64.len());
                    if encoded_bytes > max_body_bytes {
                        bail!("remote input files exceed worker payload limit");
                    }
                    input_files.insert(name.clone(), b64);
                    *item = json!(format!("@input:{name}"));
                }
            }
        }
        if let Some(fighters) = obj.get_mut("fighters").and_then(Value::as_array_mut) {
            for (idx, fighter) in fighters.iter_mut().enumerate() {
                if let Some(av_path) = fighter
                    .get("avatar_png")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    && Path::new(&av_path).exists()
                    && let Ok(bytes) = tokio::fs::read(&av_path).await
                {
                    let name = format!("avatar_{idx}.png");
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    encoded_bytes = encoded_bytes.saturating_add(b64.len());
                    if encoded_bytes > max_body_bytes {
                        bail!("remote input files exceed worker payload limit");
                    }
                    input_files.insert(name.clone(), b64);
                    fighter["avatar_png"] = json!(format!("@input:{name}"));
                }
            }
        }
    }

    Ok((cloned, input_files, output_paths))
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

    let mut child = command.spawn().with_context(|| {
        format!(
            "starting MuJoCo Python runner '{}' for '{}'",
            runner.python,
            script_path.display()
        )
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&stdin_bytes)
            .await
            .context("writing JSON payload to MuJoCo script")?;
        // Dropping `stdin` closes the pipe so Python sees EOF.
    }

    let timeout = Duration::from_secs(runner.timeout_secs.max(1));
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| {
            anyhow!(
                "MuJoCo script '{}' timed out after {}s",
                script_rel_path,
                timeout.as_secs()
            )
        })?
        .context("waiting for MuJoCo script")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Prefer the structured JSON error printed to stdout when available.
    if let Ok(parsed) = serde_json::from_str::<Value>(stdout.trim()) {
        if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(parsed);
        }
        if let Some(err) = parsed.get("error").and_then(Value::as_str) {
            bail!("MuJoCo error: {err}");
        }
    }

    if !output.status.success() {
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!(
                "MuJoCo script '{}' exited with status {}",
                script_rel_path,
                output.status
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

    let payload = json!({
        "mjcf": req.xml,
        "output_mp4": output_mp4.to_string_lossy(),
        "duration": req.duration,
        "fps": DEFAULT_FPS,
        "width": req.width,
        "height": req.height,
        "camera": req.camera,
        "initial_velocities": req.initial_velocities,
        "controls": req.controls,
        "keyframe_png": mid_png.to_string_lossy(),
        "final_keyframe_png": final_png.to_string_lossy(),
    });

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
    if mp4.len() > MAX_VIDEO_BYTES {
        bail!(
            "rendered MP4 is too large for Discord ({:.1} MB; maximum is {:.0} MB). Try shorter duration or smaller dimensions.",
            mp4.len() as f64 / (1024.0 * 1024.0),
            MAX_VIDEO_BYTES as f64 / (1024.0 * 1024.0),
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
            (r#"<mujoco><compiler meshdir="/tmp"/></mujoco>"#, "meshdir"),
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
        let err = build_remote_request_body("media_studio.py", &payload, 1024)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("limit"),
            "expected payload limit error, got: {err:#}"
        );

        // With a generous cap, building succeeds and returns serialized JSON bytes.
        let (bytes, outputs) = build_remote_request_body("media_studio.py", &payload, 16 * 1024)
            .await
            .unwrap();
        assert!(bytes.len() <= 16 * 1024);
        assert_eq!(outputs.get("output_file"), Some(&out_png));
    }
}
