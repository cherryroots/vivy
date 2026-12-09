//! Shared headless MuJoCo runner: validates MJCF XML, invokes Python simulation scripts
//! with a JSON stdin/stdout protocol, and returns rendered MP4 videos.
//!
//! Nothing here knows about a specific feature, so both chat tools (like `simulate_physics`)
//! and games can share the same runner.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::util::env_key;

/// Maximum MJCF XML size in bytes (64 KB).
pub const MAX_MJCF_BYTES: usize = 64 * 1024;

/// Maximum rendered MP4 size in bytes (10 MB, Discord's standard upload cap).
pub const MAX_VIDEO_BYTES: usize = 10 * 1024 * 1024;

/// Default script timeout in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Default frame rate for `render_mjcf`.
const DEFAULT_FPS: u32 = 30;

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

/// Spawns a MuJoCo Python script, writes `payload` as JSON to stdin, enforces the runner's
/// timeout (killing the child on timeout), and parses the JSON object printed to stdout.
pub async fn run_script(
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
    pub width: u32,
    pub height: u32,
    pub camera: Option<&'a str>,
    pub initial_velocities: &'a Value,
    pub controls: &'a Value,
}

/// Rendered simulation output: the H.264 MP4 bytes plus mid-action and final keyframe PNGs.
pub struct RenderResult {
    pub mp4: Vec<u8>,
    pub keyframes: Vec<Vec<u8>>,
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

    run_script(runner, RENDER_SCRIPT, &payload).await?;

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

    Ok(RenderResult { mp4, keyframes })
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
}
