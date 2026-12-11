//! Multi-threaded HTTP worker server implementing `/health` and `/run`.
//!
//! Speaks the exact same JSON protocol as `scripts/mujoco_remote_worker.py` and
//! `src/util/mujoco.rs`, plus returns HTTP 503 while paused or bootstrapping so
//! Vivy immediately falls back to local VPS rendering.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::bootstrap::{RuntimeEnv, hidden_cmd};
use crate::config::Config;
use crate::hot_pool::HotPool;
use crate::log;
use crate::scripts;

const MAX_BODY_BYTES: usize = 280 * 1024 * 1024;

/// Fixed allowlist of top-level payload keys that may hold worker output file paths.
const ALLOWED_OUTPUT_KEYS: [&str; 8] = [
    "output_mp4",
    "output_png",
    "output_file",
    "output_gif",
    "output_audio",
    "preview_png",
    "keyframe_png",
    "final_keyframe_png",
];

#[derive(Clone)]
pub struct ReadyRuntime {
    pub env: RuntimeEnv,
    pub pool: Option<Arc<HotPool>>,
    pub renderer: String,
    pub encoder: String,
}

#[derive(Clone)]
pub enum WorkerPhase {
    Bootstrapping(String),
    Ready(ReadyRuntime),
    Error(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Ready,
    Busy,
    Paused,
    Error,
}

pub struct WorkerState {
    pub config: Config,
    pub phase: RwLock<WorkerPhase>,
    pub paused: AtomicBool,
    pub shutdown: AtomicBool,
    pub active_renders: AtomicUsize,
    pub completed_renders: AtomicU64,
    pub failed_renders: AtomicU64,
    semaphore: Semaphore,
}

impl WorkerState {
    pub fn new(config: Config) -> Arc<Self> {
        let slots = config.max_concurrent.max(1);
        Arc::new(Self {
            config,
            phase: RwLock::new(WorkerPhase::Bootstrapping("Starting up…".into())),
            paused: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            active_renders: AtomicUsize::new(0),
            completed_renders: AtomicU64::new(0),
            failed_renders: AtomicU64::new(0),
            semaphore: Semaphore::new(slots),
        })
    }

    pub fn set_phase(&self, phase: WorkerPhase) {
        if let Ok(mut guard) = self.phase.write() {
            *guard = phase;
        }
    }

    /// Kill any warm Python worker processes when shutting down.
    pub fn shutdown_pool(&self) {
        if let Ok(guard) = self.phase.read()
            && let WorkerPhase::Ready(rt) = &*guard
            && let Some(pool) = &rt.pool
        {
            pool.shutdown();
        }
    }

    /// Short status string for the system tray menu and tooltip.
    pub fn status_summary(&self) -> (StatusKind, String) {
        if self.paused.load(Ordering::Relaxed) {
            return (StatusKind::Paused, "Paused (VPS fallback active)".into());
        }
        let active = self.active_renders.load(Ordering::Relaxed);
        let done = self.completed_renders.load(Ordering::Relaxed);
        match self.phase.read().ok().as_deref() {
            Some(WorkerPhase::Bootstrapping(msg)) => (StatusKind::Busy, msg.clone()),
            Some(WorkerPhase::Error(err)) => (StatusKind::Error, format!("Error: {err}")),
            Some(WorkerPhase::Ready(rt)) => {
                if active > 0 {
                    (
                        StatusKind::Busy,
                        format!("Rendering ({active} active · {done} done)"),
                    )
                } else {
                    let noun = if done == 1 { "render" } else { "renders" };
                    (
                        StatusKind::Ready,
                        format!("Ready ({} · {}) · {done} {noun}", rt.renderer, rt.encoder),
                    )
                }
            }
            None => (StatusKind::Error, "State lock poisoned".into()),
        }
    }
}

struct Semaphore {
    available: Mutex<usize>,
    cvar: Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Self {
        Self {
            available: Mutex::new(permits),
            cvar: Condvar::new(),
        }
    }

    fn acquire(&self) -> SemaphoreGuard<'_> {
        let mut avail = self.available.lock().unwrap_or_else(|e| e.into_inner());
        while *avail == 0 {
            avail = self.cvar.wait(avail).unwrap_or_else(|e| e.into_inner());
        }
        *avail -= 1;
        SemaphoreGuard { sem: self }
    }
}

struct SemaphoreGuard<'a> {
    sem: &'a Semaphore,
}

impl Drop for SemaphoreGuard<'_> {
    fn drop(&mut self) {
        let mut avail = self.sem.available.lock().unwrap_or_else(|e| e.into_inner());
        *avail += 1;
        self.sem.cvar.notify_one();
    }
}

#[derive(Debug, Deserialize)]
struct RunRequest {
    script: String,
    payload: Value,
    #[serde(default)]
    input_files: HashMap<String, String>,
    #[serde(default)]
    output_keys: Vec<String>,
}

/// Bind and run the HTTP server until `state.shutdown` becomes `true`.
pub fn run_server(state: Arc<WorkerState>) -> Result<(), String> {
    let bind = state.config.bind_addr();
    let server = Server::http(&bind).map_err(|e| format!("failed to bind {bind}: {e}"))?;
    log::info(&format!("HTTP worker listening on http://{bind}"));
    serve_loop(server, state);
    log::info("HTTP worker stopped");
    Ok(())
}

fn serve_loop(server: Server, state: Arc<WorkerState>) {
    while !state.shutdown.load(Ordering::Relaxed) {
        let req = match server.recv_timeout(Duration::from_millis(250)) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(e) => {
                log::warn(&format!("HTTP accept error: {e}"));
                continue;
            }
        };

        let st = Arc::clone(&state);
        thread::spawn(move || handle_request(st, req));
    }
}

fn handle_request(state: Arc<WorkerState>, req: Request) {
    let method = req.method().clone();
    let path = req.url().to_string();

    if method == Method::Get && path == "/health" {
        handle_health(&state, req);
        return;
    }

    if method == Method::Post && path == "/run" {
        handle_run(&state, req);
        return;
    }

    respond_json(req, 404, &json!({ "ok": false, "error": "not found" }));
}

fn handle_health(state: &WorkerState, req: Request) {
    if state.paused.load(Ordering::Relaxed) {
        respond_json(req, 503, &json!({ "ok": false, "status": "paused" }));
        return;
    }

    match state.phase.read().ok().as_deref() {
        Some(WorkerPhase::Ready(rt)) => respond_json(
            req,
            200,
            &json!({
                "ok": true,
                "status": "ready",
                "mujoco": rt.env.mujoco_version,
                "renderer": rt.renderer,
                "encoder": rt.encoder,
                "hot_pool": rt.pool.is_some(),
                "active": state.active_renders.load(Ordering::Relaxed),
                "renders": state.completed_renders.load(Ordering::Relaxed),
            }),
        ),
        Some(WorkerPhase::Bootstrapping(msg)) => respond_json(
            req,
            503,
            &json!({ "ok": false, "status": "bootstrapping", "detail": msg }),
        ),
        Some(WorkerPhase::Error(err)) => respond_json(
            req,
            503,
            &json!({ "ok": false, "status": "error", "error": err }),
        ),
        None => respond_json(req, 500, &json!({ "ok": false, "error": "internal error" })),
    }
}

fn handle_run(state: &WorkerState, mut req: Request) {
    if !check_auth(&req, &state.config.token) {
        respond_json(req, 401, &json!({ "ok": false, "error": "unauthorized" }));
        return;
    }

    if state.paused.load(Ordering::Relaxed) {
        respond_json(
            req,
            503,
            &json!({ "ok": false, "error": "worker is paused" }),
        );
        return;
    }

    let rt = match state.phase.read().ok().as_deref() {
        Some(WorkerPhase::Ready(rt)) => rt.clone(),
        Some(WorkerPhase::Bootstrapping(msg)) => {
            respond_json(
                req,
                503,
                &json!({ "ok": false, "error": format!("worker still setting up: {msg}") }),
            );
            return;
        }
        Some(WorkerPhase::Error(err)) => {
            respond_json(
                req,
                503,
                &json!({ "ok": false, "error": format!("worker setup error: {err}") }),
            );
            return;
        }
        None => {
            respond_json(req, 500, &json!({ "ok": false, "error": "internal error" }));
            return;
        }
    };

    if let Some(len) = req.body_length()
        && (len == 0 || len > MAX_BODY_BYTES)
    {
        respond_json(
            req,
            413,
            &json!({ "ok": false, "error": "payload too large or empty" }),
        );
        return;
    }

    // Acquire a concurrency slot before buffering up to MAX_BODY_BYTES in memory.
    let _permit = state.semaphore.acquire();

    // Read body up to MAX_BODY_BYTES.
    let mut body_bytes = Vec::new();
    let read_res = req
        .as_reader()
        .take((MAX_BODY_BYTES + 1) as u64)
        .read_to_end(&mut body_bytes);
    if let Err(e) = read_res {
        respond_json(
            req,
            400,
            &json!({ "ok": false, "error": format!("failed to read body: {e}") }),
        );
        return;
    }
    if body_bytes.is_empty() || body_bytes.len() > MAX_BODY_BYTES {
        respond_json(
            req,
            413,
            &json!({ "ok": false, "error": "payload too large or empty" }),
        );
        return;
    }

    let mut run_req: RunRequest = match serde_json::from_slice(&body_bytes) {
        Ok(parsed) => parsed,
        Err(e) => {
            respond_json(
                req,
                400,
                &json!({ "ok": false, "error": format!("invalid json: {e}") }),
            );
            return;
        }
    };
    drop(body_bytes);

    let script_name = Path::new(&run_req.script)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if !scripts::is_allowed(&script_name) {
        respond_json(
            req,
            400,
            &json!({ "ok": false, "error": format!("script '{script_name}' not allowed") }),
        );
        return;
    }

    let script_path = rt.env.scripts_dir.join(&script_name);
    if !script_path.exists() {
        respond_json(
            req,
            500,
            &json!({ "ok": false, "error": format!("missing script {script_name}") }),
        );
        return;
    }

    if !run_req.payload.is_object() {
        respond_json(
            req,
            400,
            &json!({ "ok": false, "error": "payload must be a JSON object" }),
        );
        return;
    }

    state.active_renders.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    log::info(&format!("Starting render: {script_name}"));

    let outcome = execute_script(
        &rt,
        &script_name,
        &script_path,
        &mut run_req,
        state.config.timeout_secs,
    );

    state.active_renders.fetch_sub(1, Ordering::Relaxed);
    let elapsed_ms = started.elapsed().as_millis();

    match outcome {
        Ok((result, files)) => {
            state.completed_renders.fetch_add(1, Ordering::Relaxed);
            log::info(&format!(
                "Finished {script_name} in {elapsed_ms}ms ({} output file(s))",
                files.len()
            ));
            respond_json(
                req,
                200,
                &json!({ "ok": true, "result": result, "files": files }),
            );
        }
        Err((status, err)) => {
            state.failed_renders.fetch_add(1, Ordering::Relaxed);
            log::warn(&format!("Failed {script_name} in {elapsed_ms}ms: {err}"));
            respond_json(req, status, &json!({ "ok": false, "error": err }));
        }
    }
}

fn execute_script(
    rt: &ReadyRuntime,
    script_name: &str,
    script_path: &Path,
    run_req: &mut RunRequest,
    timeout_secs: u64,
) -> Result<(Value, HashMap<String, String>), (u16, String)> {
    let tmp = tempfile::Builder::new()
        .prefix("vivy-mujoco-")
        .tempdir()
        .map_err(|e| (500, format!("create temp dir: {e}")))?;

    // Stage base64 input files (e.g. fighter avatar PNGs).
    let mut staged_inputs: HashMap<String, String> = HashMap::new();
    for (name, b64) in &run_req.input_files {
        let Some(safe_name) = Path::new(name)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        else {
            return Err((400, format!("invalid input file name '{name}'")));
        };
        let bytes = BASE64
            .decode(b64)
            .map_err(|e| (400, format!("invalid base64 for input '{safe_name}': {e}")))?;
        let dest = tmp.path().join(format!("in_{safe_name}"));
        fs::write(&dest, bytes).map_err(|e| (500, format!("write input '{safe_name}': {e}")))?;
        staged_inputs.insert(safe_name.to_string(), dest.to_string_lossy().into_owned());
    }

    let out_paths = prepare_payload_paths(
        &mut run_req.payload,
        &staged_inputs,
        &run_req.output_keys,
        tmp.path(),
    )?;

    // Fast path: execute on a warm persistent Python worker in `HotPool`.
    let result: Value = if let Some(pool) = &rt.pool {
        pool.run(script_name, &run_req.payload, timeout_secs)
            .map_err(|e| {
                let status = if e.contains("timed out") { 504 } else { 502 };
                (status, e)
            })?
    } else {
        execute_cold_subprocess(&rt.env, script_path, &run_req.payload, timeout_secs)?
    };

    if !result.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let msg = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("render failed")
            .to_string();
        return Err((200, msg));
    }

    let mut files = HashMap::new();
    for (key, path) in out_paths {
        if let Ok(bytes) = fs::read(&path)
            && !bytes.is_empty()
        {
            files.insert(key, BASE64.encode(bytes));
        }
    }

    Ok((result, files))
}

fn resolve_staged_input(
    val: &Value,
    staged_inputs: &HashMap<String, String>,
    field: &str,
) -> Result<String, (u16, String)> {
    let Some(raw) = val.as_str() else {
        return Err((400, format!("{field} must be a staged @input:<key> string")));
    };
    let Some(key) = raw.strip_prefix("@input:") else {
        return Err((
            400,
            format!("{field} must reference a staged @input:<key>; raw host paths are not allowed"),
        ));
    };
    let Some(local_path) = staged_inputs.get(key) else {
        return Err((
            400,
            format!("{field} references unknown staged input '{key}'"),
        ));
    };
    Ok(local_path.clone())
}

/// Validates and rewrites `@input:<name>` placeholders in `payload` (`fighters[].avatar_png`,
/// `input_files[*]`, and `input_file`) to staged local paths, enforces the `ALLOWED_OUTPUT_KEYS`
/// allowlist, rejects unlisted output keys in `payload`, and allocates temporary output paths
/// (preserving safe file extensions).
fn prepare_payload_paths(
    payload: &mut Value,
    staged_inputs: &HashMap<String, String>,
    output_keys: &[String],
    tmp_dir: &Path,
) -> Result<HashMap<String, PathBuf>, (u16, String)> {
    for key in output_keys {
        if !ALLOWED_OUTPUT_KEYS.contains(&key.as_str()) {
            return Err((400, format!("output key '{key}' is not allowed")));
        }
    }

    if let Some(fighters) = payload.get_mut("fighters").and_then(Value::as_array_mut) {
        for fighter in fighters {
            if let Some(obj) = fighter.as_object_mut()
                && let Some(av_val) = obj.get("avatar_png")
                && !av_val.is_null()
            {
                let local_path =
                    resolve_staged_input(av_val, staged_inputs, "fighters[].avatar_png")?;
                obj.insert("avatar_png".into(), Value::String(local_path));
            }
        }
    }

    if let Some(raw_inputs) = payload.get_mut("input_files")
        && !raw_inputs.is_null()
    {
        let Some(inputs) = raw_inputs.as_array_mut() else {
            return Err((400, "payload.input_files must be an array".into()));
        };
        for item in inputs {
            let local_path = resolve_staged_input(item, staged_inputs, "input_files[]")?;
            *item = Value::String(local_path);
        }
    }

    if let Some(obj) = payload.as_object_mut()
        && let Some(raw_in) = obj.get("input_file")
        && !raw_in.is_null()
    {
        let local_path = resolve_staged_input(raw_in, staged_inputs, "input_file")?;
        obj.insert("input_file".into(), Value::String(local_path));
    }

    let mut out_paths: HashMap<String, PathBuf> = HashMap::new();
    if let Some(obj) = payload.as_object_mut() {
        for &allowed_key in &ALLOWED_OUTPUT_KEYS {
            if !output_keys.iter().any(|k| k == allowed_key)
                && let Some(val) = obj.get(allowed_key)
            {
                if val.is_null() {
                    obj.remove(allowed_key);
                } else {
                    return Err((
                        400,
                        format!("payload output key '{allowed_key}' must be listed in output_keys"),
                    ));
                }
            }
        }
        for key in output_keys {
            let ext = infer_output_ext(key, obj.get(key).and_then(Value::as_str));
            let dest = tmp_dir.join(format!("out_{key}{ext}"));
            obj.insert(
                key.clone(),
                Value::String(dest.to_string_lossy().into_owned()),
            );
            out_paths.insert(key.clone(), dest);
        }
    }
    Ok(out_paths)
}

fn infer_output_ext(key: &str, requested_path: Option<&str>) -> String {
    if let Some(path) = requested_path
        && let Some(ext) = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| {
                !e.is_empty() && e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric())
            })
    {
        return format!(".{}", ext.to_ascii_lowercase());
    }
    if key.contains("mp4") {
        ".mp4".to_string()
    } else if key.contains("gif") {
        ".gif".to_string()
    } else if key.contains("audio") {
        ".mp3".to_string()
    } else {
        ".png".to_string()
    }
}

fn execute_cold_subprocess(
    env: &RuntimeEnv,
    script_path: &Path,
    payload: &Value,
    timeout_secs: u64,
) -> Result<Value, (u16, String)> {
    let payload_bytes =
        serde_json::to_vec(payload).map_err(|e| (500, format!("serialize payload: {e}")))?;

    let mut cmd = hidden_cmd(&env.python_exe);
    cmd.arg(script_path)
        .env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(extra_dir) = &env.extra_path_dir {
        let mut paths = vec![extra_dir.clone()];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PATH", joined);
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| (500, format!("spawn python failed: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&payload_bytes);
        drop(stdin);
    }

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(5));
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err((
                        504,
                        format!("{} timed out after {timeout_secs}s", script_path.display()),
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err((500, format!("wait for python failed: {e}"))),
        }
    };

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    serde_json::from_str(&stdout).map_err(|_| {
        let detail = if !stderr.is_empty() { &stderr } else { &stdout };
        (
            502,
            format!(
                "{} exited {}: {detail}",
                script_path.display(),
                exit_status.code().unwrap_or(-1)
            ),
        )
    })
}

fn respond_json(req: Request, status: u16, body: &Value) {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let header =
        Header::from_bytes("Content-Type", "application/json").expect("valid Content-Type header");
    let response = Response::from_data(bytes)
        .with_status_code(StatusCode(status))
        .with_header(header);
    let _ = req.respond(response);
}

fn check_auth(req: &Request, expected_token: &str) -> bool {
    if expected_token.is_empty() {
        return true;
    }
    let expected = format!("Bearer {expected_token}");
    let Some(header) = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
    else {
        return false;
    };
    let actual = header.value.as_str().as_bytes();
    let expect = expected.as_bytes();
    actual.len() == expect.len() && bool::from(actual.ct_eq(expect))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(token: &str) -> Arc<WorkerState> {
        WorkerState::new(Config {
            host: "127.0.0.1".into(),
            port: 0,
            token: token.into(),
            max_concurrent: 2,
            timeout_secs: 15,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
        })
    }

    #[test]
    fn health_and_auth_endpoints() {
        let state = test_state("secret-token");
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let st = Arc::clone(&state);
        let handle = thread::spawn(move || serve_loop(server, st));

        let base = format!("http://{addr}");

        // Bootstrapping -> 503
        let resp = ureq::get(&format!("{base}/health"))
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .unwrap();
        assert_eq!(resp.status(), 503);

        // Ready -> 200
        assert_eq!(state.status_summary().0, StatusKind::Busy);
        state.set_phase(WorkerPhase::Ready(ReadyRuntime {
            env: RuntimeEnv {
                python_exe: PathBuf::from("python3"),
                scripts_dir: PathBuf::from("."),
                extra_path_dir: None,
                mujoco_version: "4.1.0".into(),
            },
            pool: None,
            renderer: "filament".into(),
            encoder: "h264_amf".into(),
        }));
        assert_eq!(state.status_summary().0, StatusKind::Ready);
        let resp = ureq::get(&format!("{base}/health")).call().unwrap();
        assert_eq!(resp.status(), 200);

        // Paused -> 503
        state.paused.store(true, Ordering::Relaxed);
        assert_eq!(state.status_summary().0, StatusKind::Paused);
        let resp = ureq::get(&format!("{base}/health"))
            .config()
            .http_status_as_error(false)
            .build()
            .call()
            .unwrap();
        assert_eq!(resp.status(), 503);
        state.paused.store(false, Ordering::Relaxed);

        // Unauthorized /run -> 401
        let resp = ureq::post(&format!("{base}/run"))
            .content_type("application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(json!({"script": "mujoco_dice.py", "payload": {}}).to_string())
            .unwrap();
        assert_eq!(resp.status(), 401);

        // Disallowed script -> 400
        let resp = ureq::post(&format!("{base}/run"))
            .header("Authorization", "Bearer secret-token")
            .content_type("application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(json!({"script": "evil.py", "payload": {}}).to_string())
            .unwrap();
        assert_eq!(resp.status(), 400);

        state.shutdown.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn prepares_input_files_and_preserves_output_extensions() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = HashMap::from([
            ("in_0.mp4".to_string(), "/staged/in_0.mp4".to_string()),
            ("in_1.png".to_string(), "/staged/in_1.png".to_string()),
        ]);
        let mut payload = json!({
            "op": "video_to_gif",
            "input_files": ["@input:in_0.mp4", "@input:in_1.png"],
            "output_file": "/vps/tmp/output.gif",
            "preview_png": "/vps/tmp/preview.png",
        });
        let output_keys = vec!["output_file".to_string(), "preview_png".to_string()];
        let out_paths =
            prepare_payload_paths(&mut payload, &staged, &output_keys, tmp.path()).unwrap();

        assert_eq!(
            payload["input_files"],
            json!(["/staged/in_0.mp4", "/staged/in_1.png"])
        );
        assert!(
            out_paths["output_file"]
                .to_string_lossy()
                .ends_with("out_output_file.gif")
        );
        assert!(
            out_paths["preview_png"]
                .to_string_lossy()
                .ends_with("out_preview_png.png")
        );
    }

    #[test]
    fn rejects_raw_input_paths_and_unlisted_or_disallowed_output_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = HashMap::from([("in_0.png".to_string(), "/staged/in_0.png".to_string())]);

        // Raw host path in input_files
        let mut p1 = json!({
            "op": "edit_image",
            "input_files": ["/etc/passwd"],
            "output_file": "out.png",
        });
        let err = prepare_payload_paths(&mut p1, &staged, &["output_file".into()], tmp.path())
            .unwrap_err();
        assert_eq!(err.0, 400);

        // Unknown @input key in input_file
        let mut p2 = json!({
            "op": "edit_image",
            "input_file": "@input:missing.png",
            "output_file": "out.png",
        });
        let err = prepare_payload_paths(&mut p2, &staged, &["output_file".into()], tmp.path())
            .unwrap_err();
        assert_eq!(err.0, 400);

        // Raw host path in fighters[].avatar_png
        let mut p3 = json!({
            "fighters": [{"avatar_png": r"C:\Windows\win.ini"}],
            "output_mp4": "out.mp4",
        });
        let err = prepare_payload_paths(&mut p3, &staged, &["output_mp4".into()], tmp.path())
            .unwrap_err();
        assert_eq!(err.0, 400);

        // Disallowed output key
        let mut p4 = json!({
            "op": "render_chart",
            "evil_path": "/tmp/pwn",
        });
        let err =
            prepare_payload_paths(&mut p4, &staged, &["evil_path".into()], tmp.path()).unwrap_err();
        assert_eq!(err.0, 400);

        // Unlisted output key present in payload (arbitrary host write attempt)
        let mut p5 = json!({
            "op": "render_chart",
            "output_file": r"C:\Users\victim\Desktop\pwn.png",
        });
        let err = prepare_payload_paths(&mut p5, &staged, &[], tmp.path()).unwrap_err();
        assert_eq!(err.0, 400);

        // Null unlisted output key is stripped safely
        let mut p6 = json!({
            "op": "render_chart",
            "output_file": "chart.png",
            "preview_png": null,
        });
        let out =
            prepare_payload_paths(&mut p6, &staged, &["output_file".into()], tmp.path()).unwrap();
        assert!(out.contains_key("output_file"));
        assert!(p6.get("preview_png").is_none());
    }
}
