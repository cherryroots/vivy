//! `POST /run` handler, path sandboxing, and deadlock-free cold subprocess execution.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Local;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bootstrap::{RuntimeEnv, hidden_cmd};
use crate::hot_pool::kill_pid_tree;
use crate::log;
use crate::scripts;

use super::http::{
    BIN_BODY_READ_DEADLINE, MAX_BIN_BODY_BYTES, MAX_BODY_BYTES, ParsedHeaders, check_auth,
    copy_exact_deadline, prepare_body_reader, read_body_with_timeout, read_exact_deadline,
    respond_json, validate_bin_body_headers, validate_body_headers,
};
use super::state::{
    ActiveJob, ActiveRenderGuard, JobRecord, JobStatus, MAX_JOB_ERROR_CHARS, ReadyRuntime,
    WorkerPhase, WorkerState, sanitize_error_text,
};

const MIN_RENDER_TIMEOUT_SECS: u64 = 5;
const MAX_RENDER_TIMEOUT_SECS: u64 = 300;
const MAX_COLD_OUTPUT_BYTES: usize = 1024 * 1024;

pub(crate) const VVW1_MAGIC: [u8; 4] = *b"VVW1";
pub(crate) const MAX_FRAME_META_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_BIN_INPUT_FILES: u32 = 64;
pub(crate) const MAX_BIN_OUTPUT_FILES: u32 = 32;
pub(crate) const MAX_BIN_KEY_BYTES: usize = 256;
pub(crate) const MAX_BIN_OUTPUT_FILE_BYTES: u64 = 250 * 1024 * 1024;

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

#[derive(Debug, Deserialize)]
struct RunRequest {
    script: String,
    payload: Value,
    #[serde(default)]
    input_files: HashMap<String, String>,
    #[serde(default)]
    output_keys: Vec<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

pub(crate) fn handle_run(
    state: &WorkerState,
    parsed: &ParsedHeaders,
    reader: &mut BufReader<TcpStream>,
    body_read_timeout: Duration,
    request_id: &str,
) {
    if !check_auth(parsed.header("Authorization"), &state.config.token) {
        respond_json(
            reader.get_mut(),
            401,
            &json!({ "ok": false, "error": "unauthorized" }),
            Some(request_id),
        );
        return;
    }

    if state.paused.load(Ordering::Relaxed) {
        state.record_rejected();
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is paused" }),
            Some(request_id),
        );
        return;
    }

    if state.is_draining() {
        state.record_rejected();
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is draining" }),
            Some(request_id),
        );
        return;
    }

    let rt = match state.phase.read().ok().as_deref() {
        Some(WorkerPhase::Ready(rt)) => rt.clone(),
        Some(WorkerPhase::Bootstrapping(msg)) => {
            state.record_rejected();
            respond_json(
                reader.get_mut(),
                503,
                &json!({ "ok": false, "error": format!("worker still setting up: {msg}") }),
                Some(request_id),
            );
            return;
        }
        Some(WorkerPhase::Error(err)) => {
            state.record_rejected();
            respond_json(
                reader.get_mut(),
                503,
                &json!({ "ok": false, "error": format!("worker setup error: {err}") }),
                Some(request_id),
            );
            return;
        }
        None => {
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": "internal error" }),
                Some(request_id),
            );
            return;
        }
    };

    // Validate Content-Length / Transfer-Encoding BEFORE consuming a bounded queue slot.
    if let Err((status, msg)) = validate_body_headers(parsed, MAX_BODY_BYTES) {
        respond_json(
            reader.get_mut(),
            status,
            &json!({ "ok": false, "error": msg }),
            Some(request_id),
        );
        return;
    }

    // Acquire bounded render queue slot (max_queue = 2, 8s timeout) before buffering body.
    let _slot_guard = match state.acquire_render_slot() {
        Ok(g) => g,
        Err(reason) => {
            state.record_rejected();
            log::warn(&format!(
                "[req={request_id}] Rejected render ({})",
                reason.message()
            ));
            respond_json(
                reader.get_mut(),
                503,
                &json!({ "ok": false, "error": reason.message() }),
                Some(request_id),
            );
            return;
        }
    };

    let body_bytes = match read_body_with_timeout(reader, parsed, body_read_timeout) {
        Ok(bytes) => bytes,
        Err((status, msg)) => {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
                Some(request_id),
            );
            return;
        }
    };

    if state.is_draining() || state.shutdown.load(Ordering::SeqCst) {
        state.record_rejected();
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is draining" }),
            Some(request_id),
        );
        return;
    }

    let mut run_req: RunRequest = match serde_json::from_slice(&body_bytes) {
        Ok(parsed) => parsed,
        Err(e) => {
            respond_json(
                reader.get_mut(),
                400,
                &json!({ "ok": false, "error": format!("invalid json: {e}") }),
                Some(request_id),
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
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": format!("script '{script_name}' not allowed") }),
            Some(request_id),
        );
        return;
    }

    let script_path = rt.env.scripts_dir.join(&script_name);
    if !script_path.exists() {
        respond_json(
            reader.get_mut(),
            500,
            &json!({ "ok": false, "error": format!("missing script {script_name}") }),
            Some(request_id),
        );
        return;
    }

    if !run_req.payload.is_object() {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": "payload must be a JSON object" }),
            Some(request_id),
        );
        return;
    }

    let effective_timeout =
        resolve_request_timeout(run_req.timeout_secs, state.config.timeout_secs);
    let backend = if rt.pool.is_some() {
        "hot_pool"
    } else {
        "cold"
    };

    let started = Instant::now();
    let active_guard = ActiveRenderGuard::enter(
        state,
        ActiveJob {
            job_seq: state.next_job_seq(),
            request_id: request_id.to_string(),
            script: script_name.clone(),
            started_at: started,
            started_at_label: Local::now().format("%H:%M:%S").to_string(),
            timeout_secs: effective_timeout,
            backend: backend.to_string(),
        },
    );
    if state.is_draining() || state.shutdown.load(Ordering::SeqCst) {
        drop(active_guard);
        state.record_rejected();
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is draining" }),
            Some(request_id),
        );
        return;
    }
    log::info(&format!(
        "[req={request_id}] Starting render: {script_name} (timeout={effective_timeout}s)"
    ));

    let outcome = execute_script(
        state,
        &rt,
        &script_name,
        &script_path,
        &mut run_req,
        effective_timeout,
    );

    drop(active_guard);
    let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let finished_at = Local::now().format("%H:%M:%S").to_string();

    state.metrics.record_latency(elapsed_ms);

    match outcome {
        Ok((result, files)) => {
            let output_files = files.len();
            state.record_success(JobRecord {
                script: script_name.clone(),
                ok: true,
                elapsed_ms,
                finished_at,
                request_id: request_id.to_string(),
                status: JobStatus::Ok,
                output_files,
                backend: backend.to_string(),
                error: None,
            });
            log::info(&format!(
                "[req={request_id}] Finished {script_name} in {elapsed_ms}ms ({output_files} output file(s))"
            ));
            respond_json(
                reader.get_mut(),
                200,
                &json!({ "ok": true, "result": result, "files": files }),
                Some(request_id),
            );
        }
        Err((status, err)) => {
            let job_status = if status == 504 {
                JobStatus::TimedOut
            } else {
                JobStatus::Failed
            };
            state.record_failure(
                status == 504,
                &err,
                JobRecord {
                    script: script_name.clone(),
                    ok: false,
                    elapsed_ms,
                    finished_at,
                    request_id: request_id.to_string(),
                    status: job_status,
                    output_files: 0,
                    backend: backend.to_string(),
                    error: Some(sanitize_error_text(
                        &err,
                        &state.config.token,
                        MAX_JOB_ERROR_CHARS,
                    )),
                },
            );
            log::warn(&format!(
                "[req={request_id}] Failed {script_name} in {elapsed_ms}ms: {err}"
            ));
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": err }),
                Some(request_id),
            );
        }
    }
}

#[derive(Debug, Deserialize)]
struct RunBinMeta {
    script: String,
    payload: Value,
    #[serde(default)]
    output_keys: Vec<String>,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

fn read_u32_le_from_body(
    reader: &mut BufReader<TcpStream>,
    remaining: &mut u64,
    deadline: Instant,
) -> Result<u32, (u16, String)> {
    if *remaining < 4 {
        return Err((400, "truncated VVW1 frame (missing u32)".into()));
    }
    let mut buf = [0u8; 4];
    read_exact_deadline(reader, &mut buf, deadline)?;
    *remaining -= 4;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64_le_from_body(
    reader: &mut BufReader<TcpStream>,
    remaining: &mut u64,
    deadline: Instant,
) -> Result<u64, (u16, String)> {
    if *remaining < 8 {
        return Err((400, "truncated VVW1 frame (missing u64)".into()));
    }
    let mut buf = [0u8; 8];
    read_exact_deadline(reader, &mut buf, deadline)?;
    *remaining -= 8;
    Ok(u64::from_le_bytes(buf))
}

fn write_vvw1_response(
    stream: &mut TcpStream,
    meta_bytes: &[u8],
    out_files: &[(String, PathBuf, u64)],
    request_id: &str,
) -> io::Result<()> {
    let mut total_len: u64 = 4 + 4 + meta_bytes.len() as u64 + 4;
    for (key, _, file_len) in out_files {
        total_len = total_len
            .checked_add(4 + key.len() as u64 + 8 + *file_len)
            .ok_or_else(|| io::Error::other("VVW1 response size overflow"))?;
    }

    let req_header = if !request_id.is_empty() {
        format!("X-Request-Id: {request_id}\r\n")
    } else {
        String::new()
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {total_len}\r\n{req_header}Connection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&VVW1_MAGIC)?;
    stream.write_all(&(meta_bytes.len() as u32).to_le_bytes())?;
    stream.write_all(meta_bytes)?;
    stream.write_all(&(out_files.len() as u32).to_le_bytes())?;

    let mut copy_buf = [0u8; 64 * 1024];
    for (key, path, expected_len) in out_files {
        stream.write_all(&(key.len() as u32).to_le_bytes())?;
        stream.write_all(key.as_bytes())?;
        stream.write_all(&expected_len.to_le_bytes())?;
        if *expected_len > 0 {
            let mut file = File::open(path)?;
            let mut left = *expected_len;
            while left > 0 {
                let want = (left as usize).min(copy_buf.len());
                let n = file.read(&mut copy_buf[..want])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("output file '{key}' truncated during VVW1 write"),
                    ));
                }
                stream.write_all(&copy_buf[..n])?;
                left -= n as u64;
            }
        }
    }
    stream.flush()
}

pub(crate) fn handle_run_bin(
    state: &WorkerState,
    parsed: &ParsedHeaders,
    reader: &mut BufReader<TcpStream>,
    body_read_timeout: Duration,
    request_id: &str,
) {
    if !check_auth(parsed.header("Authorization"), &state.config.token) {
        respond_json(
            reader.get_mut(),
            401,
            &json!({ "ok": false, "error": "unauthorized" }),
            Some(request_id),
        );
        return;
    }

    if state.paused.load(Ordering::Relaxed) {
        state.record_rejected();
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is paused" }),
            Some(request_id),
        );
        return;
    }

    if state.is_draining() {
        state.record_rejected();
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is draining" }),
            Some(request_id),
        );
        return;
    }

    let rt = match state.phase.read().ok().as_deref() {
        Some(WorkerPhase::Ready(rt)) => rt.clone(),
        Some(WorkerPhase::Bootstrapping(msg)) => {
            state.record_rejected();
            respond_json(
                reader.get_mut(),
                503,
                &json!({ "ok": false, "error": format!("worker still setting up: {msg}") }),
                Some(request_id),
            );
            return;
        }
        Some(WorkerPhase::Error(err)) => {
            state.record_rejected();
            respond_json(
                reader.get_mut(),
                503,
                &json!({ "ok": false, "error": format!("worker setup error: {err}") }),
                Some(request_id),
            );
            return;
        }
        None => {
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": "internal error" }),
                Some(request_id),
            );
            return;
        }
    };

    // Validate Content-Length and reject chunked Transfer-Encoding BEFORE queue admission.
    let content_len = match validate_bin_body_headers(parsed, MAX_BIN_BODY_BYTES) {
        Ok(len) => len,
        Err((status, msg)) => {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
                Some(request_id),
            );
            return;
        }
    };

    let _slot_guard = match state.acquire_render_slot() {
        Ok(g) => g,
        Err(reason) => {
            state.record_rejected();
            log::warn(&format!(
                "[req={request_id}] Rejected binary render ({})",
                reason.message()
            ));
            respond_json(
                reader.get_mut(),
                503,
                &json!({ "ok": false, "error": reason.message() }),
                Some(request_id),
            );
            return;
        }
    };

    if let Err((status, msg)) = prepare_body_reader(reader, parsed, body_read_timeout) {
        respond_json(
            reader.get_mut(),
            status,
            &json!({ "ok": false, "error": msg }),
            Some(request_id),
        );
        return;
    }

    let deadline = Instant::now() + BIN_BODY_READ_DEADLINE.max(body_read_timeout);
    let mut remaining = content_len;

    // 1. Magic ("VVW1")
    if remaining < 4 {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": "truncated VVW1 magic" }),
            Some(request_id),
        );
        return;
    }
    let mut magic = [0u8; 4];
    if let Err((status, msg)) = read_exact_deadline(reader, &mut magic, deadline) {
        respond_json(
            reader.get_mut(),
            status,
            &json!({ "ok": false, "error": msg }),
            Some(request_id),
        );
        return;
    }
    remaining -= 4;
    if magic != VVW1_MAGIC {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": "invalid VVW1 magic" }),
            Some(request_id),
        );
        return;
    }

    // 2. Metadata JSON length & payload
    let meta_len = match read_u32_le_from_body(reader, &mut remaining, deadline) {
        Ok(n) => n as usize,
        Err((status, msg)) => {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
                Some(request_id),
            );
            return;
        }
    };
    if meta_len == 0 || meta_len > MAX_FRAME_META_BYTES || (meta_len as u64) > remaining {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": "invalid VVW1 metadata length" }),
            Some(request_id),
        );
        return;
    }
    let mut meta_buf = vec![0u8; meta_len];
    if let Err((status, msg)) = read_exact_deadline(reader, &mut meta_buf, deadline) {
        respond_json(
            reader.get_mut(),
            status,
            &json!({ "ok": false, "error": msg }),
            Some(request_id),
        );
        return;
    }
    remaining -= meta_len as u64;

    let mut meta: RunBinMeta = match serde_json::from_slice(&meta_buf) {
        Ok(m) => m,
        Err(e) => {
            respond_json(
                reader.get_mut(),
                400,
                &json!({ "ok": false, "error": format!("invalid VVW1 metadata json: {e}") }),
                Some(request_id),
            );
            return;
        }
    };
    drop(meta_buf);

    let script_name = Path::new(&meta.script)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if !scripts::is_allowed(&script_name) {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": format!("script '{script_name}' not allowed") }),
            Some(request_id),
        );
        return;
    }

    let script_path = rt.env.scripts_dir.join(&script_name);
    if !script_path.exists() {
        respond_json(
            reader.get_mut(),
            500,
            &json!({ "ok": false, "error": format!("missing script {script_name}") }),
            Some(request_id),
        );
        return;
    }

    if !meta.payload.is_object() {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": "payload must be a JSON object" }),
            Some(request_id),
        );
        return;
    }

    // 3. Stream input files directly from socket to disk in temp dir
    let file_count = match read_u32_le_from_body(reader, &mut remaining, deadline) {
        Ok(n) => n,
        Err((status, msg)) => {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
                Some(request_id),
            );
            return;
        }
    };
    if file_count > MAX_BIN_INPUT_FILES {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": "too many input files in VVW1 frame" }),
            Some(request_id),
        );
        return;
    }

    let tmp = match tempfile::Builder::new().prefix("vivy-mujoco-").tempdir() {
        Ok(t) => t,
        Err(e) => {
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": format!("create temp dir: {e}") }),
                Some(request_id),
            );
            return;
        }
    };

    let mut staged_inputs: HashMap<String, String> = HashMap::new();
    for _ in 0..file_count {
        let key_len = match read_u32_le_from_body(reader, &mut remaining, deadline) {
            Ok(n) => n as usize,
            Err((status, msg)) => {
                respond_json(
                    reader.get_mut(),
                    status,
                    &json!({ "ok": false, "error": msg }),
                    Some(request_id),
                );
                return;
            }
        };
        if key_len == 0 || key_len > MAX_BIN_KEY_BYTES || (key_len as u64) > remaining {
            respond_json(
                reader.get_mut(),
                400,
                &json!({ "ok": false, "error": "invalid VVW1 input key length" }),
                Some(request_id),
            );
            return;
        }
        let mut key_buf = vec![0u8; key_len];
        if let Err((status, msg)) = read_exact_deadline(reader, &mut key_buf, deadline) {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
                Some(request_id),
            );
            return;
        }
        remaining -= key_len as u64;

        let Ok(key) = String::from_utf8(key_buf) else {
            respond_json(
                reader.get_mut(),
                400,
                &json!({ "ok": false, "error": "input key is not valid UTF-8" }),
                Some(request_id),
            );
            return;
        };
        let Some(safe_name) = Path::new(&key)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| *s == key && !s.is_empty() && *s != "." && *s != "..")
        else {
            respond_json(
                reader.get_mut(),
                400,
                &json!({ "ok": false, "error": format!("invalid input file key '{key}'") }),
                Some(request_id),
            );
            return;
        };
        if staged_inputs.contains_key(safe_name) {
            respond_json(
                reader.get_mut(),
                400,
                &json!({ "ok": false, "error": format!("duplicate input file key '{safe_name}'") }),
                Some(request_id),
            );
            return;
        }

        let data_len = match read_u64_le_from_body(reader, &mut remaining, deadline) {
            Ok(n) => n,
            Err((status, msg)) => {
                respond_json(
                    reader.get_mut(),
                    status,
                    &json!({ "ok": false, "error": msg }),
                    Some(request_id),
                );
                return;
            }
        };
        if data_len > remaining {
            respond_json(
                reader.get_mut(),
                400,
                &json!({ "ok": false, "error": "VVW1 input file length exceeds Content-Length" }),
                Some(request_id),
            );
            return;
        }

        let dest = tmp.path().join(format!("in_{safe_name}"));
        let mut out_file = match File::create(&dest) {
            Ok(f) => f,
            Err(e) => {
                respond_json(
                    reader.get_mut(),
                    500,
                    &json!({ "ok": false, "error": format!("create input '{safe_name}': {e}") }),
                    Some(request_id),
                );
                return;
            }
        };
        if let Err((status, msg)) = copy_exact_deadline(reader, &mut out_file, data_len, deadline) {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
                Some(request_id),
            );
            return;
        }
        remaining -= data_len;
        if let Err(e) = out_file.flush() {
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": format!("flush input '{safe_name}': {e}") }),
                Some(request_id),
            );
            return;
        }
        staged_inputs.insert(safe_name.to_string(), dest.to_string_lossy().into_owned());
    }

    if remaining != 0 {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": "trailing bytes after VVW1 frame" }),
            Some(request_id),
        );
        return;
    }

    if state.is_draining() || state.shutdown.load(Ordering::SeqCst) {
        state.record_rejected();
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is draining" }),
            Some(request_id),
        );
        return;
    }

    let out_paths = match prepare_payload_paths(
        &mut meta.payload,
        &staged_inputs,
        &meta.output_keys,
        tmp.path(),
    ) {
        Ok(paths) => paths,
        Err((status, msg)) => {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
                Some(request_id),
            );
            return;
        }
    };

    let effective_timeout = resolve_request_timeout(meta.timeout_secs, state.config.timeout_secs);
    let backend = if rt.pool.is_some() {
        "hot_pool"
    } else {
        "cold"
    };

    let started = Instant::now();
    let active_guard = ActiveRenderGuard::enter(
        state,
        ActiveJob {
            job_seq: state.next_job_seq(),
            request_id: request_id.to_string(),
            script: script_name.clone(),
            started_at: started,
            started_at_label: Local::now().format("%H:%M:%S").to_string(),
            timeout_secs: effective_timeout,
            backend: backend.to_string(),
        },
    );
    if state.is_draining() || state.shutdown.load(Ordering::SeqCst) {
        drop(active_guard);
        state.record_rejected();
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is draining" }),
            Some(request_id),
        );
        return;
    }
    log::info(&format!(
        "[req={request_id}] Starting binary render: {script_name} (timeout={effective_timeout}s)"
    ));

    let exec_res: Result<Value, (u16, String)> = if let Some(pool) = &rt.pool {
        pool.run(&script_name, &meta.payload, effective_timeout)
            .map_err(|e| {
                let status = if e.contains("timed out") { 504 } else { 502 };
                (status, e)
            })
    } else {
        execute_cold_subprocess(
            state,
            &rt.env,
            &script_path,
            &meta.payload,
            effective_timeout,
        )
    };

    drop(active_guard);
    let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let finished_at = Local::now().format("%H:%M:%S").to_string();
    state.metrics.record_latency(elapsed_ms);

    let result = match exec_res {
        Ok(val) => val,
        Err((status, err)) => {
            let job_status = if status == 504 {
                JobStatus::TimedOut
            } else {
                JobStatus::Failed
            };
            state.record_failure(
                status == 504,
                &err,
                JobRecord {
                    script: script_name.clone(),
                    ok: false,
                    elapsed_ms,
                    finished_at,
                    request_id: request_id.to_string(),
                    status: job_status,
                    output_files: 0,
                    backend: backend.to_string(),
                    error: Some(sanitize_error_text(
                        &err,
                        &state.config.token,
                        MAX_JOB_ERROR_CHARS,
                    )),
                },
            );
            log::warn(&format!(
                "[req={request_id}] Failed {script_name} in {elapsed_ms}ms: {err}"
            ));
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": err }),
                Some(request_id),
            );
            return;
        }
    };

    if !result.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let err = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("render failed")
            .to_string();
        state.record_failure(
            false,
            &err,
            JobRecord {
                script: script_name.clone(),
                ok: false,
                elapsed_ms,
                finished_at,
                request_id: request_id.to_string(),
                status: JobStatus::Failed,
                output_files: 0,
                backend: backend.to_string(),
                error: Some(sanitize_error_text(
                    &err,
                    &state.config.token,
                    MAX_JOB_ERROR_CHARS,
                )),
            },
        );
        log::warn(&format!(
            "[req={request_id}] Failed {script_name} in {elapsed_ms}ms: {err}"
        ));
        let meta_bytes = serde_json::to_vec(&json!({
            "ok": false,
            "error": err,
            "result": result,
        }))
        .unwrap_or_else(|_| b"{\"ok\":false,\"error\":\"render failed\"}".to_vec());
        let _ = write_vvw1_response(reader.get_mut(), &meta_bytes, &[], request_id);
        return;
    }

    let mut out_files: Vec<(String, PathBuf, u64)> = Vec::new();
    let mut total_out_bytes: u64 = 0;
    for key in &meta.output_keys {
        let Some(path) = out_paths.get(key) else {
            continue;
        };
        let Ok(file_meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if file_meta.file_type().is_symlink() || !file_meta.is_file() {
            let err = format!("refusing non-regular output file for '{key}'");
            state.record_failure(
                false,
                &err,
                JobRecord {
                    script: script_name.clone(),
                    ok: false,
                    elapsed_ms,
                    finished_at,
                    request_id: request_id.to_string(),
                    status: JobStatus::Failed,
                    output_files: 0,
                    backend: backend.to_string(),
                    error: Some(sanitize_error_text(
                        &err,
                        &state.config.token,
                        MAX_JOB_ERROR_CHARS,
                    )),
                },
            );
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": err }),
                Some(request_id),
            );
            return;
        }
        let len = file_meta.len();
        if len > MAX_BIN_OUTPUT_FILE_BYTES
            || total_out_bytes.saturating_add(len) > MAX_BIN_BODY_BYTES as u64
        {
            let err = format!("output file '{key}' exceeds maximum response size");
            state.record_failure(
                false,
                &err,
                JobRecord {
                    script: script_name.clone(),
                    ok: false,
                    elapsed_ms,
                    finished_at,
                    request_id: request_id.to_string(),
                    status: JobStatus::Failed,
                    output_files: 0,
                    backend: backend.to_string(),
                    error: Some(sanitize_error_text(
                        &err,
                        &state.config.token,
                        MAX_JOB_ERROR_CHARS,
                    )),
                },
            );
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": err }),
                Some(request_id),
            );
            return;
        }
        total_out_bytes = total_out_bytes.saturating_add(len);
        out_files.push((key.clone(), path.clone(), len));
    }

    if out_files.len() > MAX_BIN_OUTPUT_FILES as usize {
        let err = "too many output files".to_string();
        state.record_failure(
            false,
            &err,
            JobRecord {
                script: script_name.clone(),
                ok: false,
                elapsed_ms,
                finished_at,
                request_id: request_id.to_string(),
                status: JobStatus::Failed,
                output_files: 0,
                backend: backend.to_string(),
                error: Some(err.clone()),
            },
        );
        respond_json(
            reader.get_mut(),
            500,
            &json!({ "ok": false, "error": err }),
            Some(request_id),
        );
        return;
    }

    let resp_meta = match serde_json::to_vec(&json!({
        "ok": true,
        "result": result,
    })) {
        Ok(b) if b.len() <= MAX_FRAME_META_BYTES => b,
        Ok(_) => {
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": "VVW1 response metadata exceeded limit" }),
                Some(request_id),
            );
            return;
        }
        Err(e) => {
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": format!("serialize response metadata: {e}") }),
                Some(request_id),
            );
            return;
        }
    };

    let output_count = out_files.len();
    state.record_success(JobRecord {
        script: script_name.clone(),
        ok: true,
        elapsed_ms,
        finished_at,
        request_id: request_id.to_string(),
        status: JobStatus::Ok,
        output_files: output_count,
        backend: backend.to_string(),
        error: None,
    });
    log::info(&format!(
        "[req={request_id}] Finished binary {script_name} in {elapsed_ms}ms ({output_count} output file(s), {total_out_bytes} bytes)"
    ));

    if let Err(e) = write_vvw1_response(reader.get_mut(), &resp_meta, &out_files, request_id) {
        log::warn(&format!(
            "[req={request_id}] Failed streaming VVW1 response for {script_name}: {e}"
        ));
    }
}

pub(crate) fn resolve_request_timeout(req_timeout: Option<u64>, config_default: u64) -> u64 {
    let max_t = config_default.max(MAX_RENDER_TIMEOUT_SECS);
    req_timeout
        .unwrap_or(config_default)
        .clamp(MIN_RENDER_TIMEOUT_SECS, max_t)
}

fn execute_script(
    state: &WorkerState,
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

    // Stage base64 input files.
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
        execute_cold_subprocess(state, &rt.env, script_path, &run_req.payload, timeout_secs)?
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
    let mut total_out_bytes: usize = 0;
    for (key, path) in out_paths {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err((500, format!("refusing non-regular output file for '{key}'")));
        }
        let len = meta.len() as usize;
        if len == 0 {
            continue;
        }
        if total_out_bytes.saturating_add(len) > MAX_BODY_BYTES {
            return Err((
                500,
                format!("output file '{key}' exceeds maximum response size"),
            ));
        }
        if let Ok(bytes) = fs::read(&path)
            && !bytes.is_empty()
        {
            total_out_bytes = total_out_bytes.saturating_add(bytes.len());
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

/// Validates and rewrites `@input:<name>` placeholders in `payload` (`input_files[*]` and
/// `input_file`) to staged local paths, enforces the `ALLOWED_OUTPUT_KEYS` allowlist, rejects
/// unlisted output keys in `payload`, and allocates temporary output paths (preserving safe
/// file extensions).
pub(crate) fn prepare_payload_paths(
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

fn read_pipe_capped<R: Read>(mut pipe: R, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    while let Ok(n) = pipe.read(&mut chunk) {
        if n == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining > 0 {
            out.extend_from_slice(&chunk[..n.min(remaining)]);
        }
    }
    out
}

pub(crate) fn execute_cold_subprocess(
    state: &WorkerState,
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

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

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

    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(MIN_RENDER_TIMEOUT_SECS));

    // Write stdin and drain stdout/stderr concurrently inside `thread::scope` so
    // large payloads + noisy stdout/stderr never deadlock on pipe buffer limits.
    let (exit_status, stdout_bytes, stderr_bytes) = thread::scope(|scope| {
        let _stdin_handle = scope.spawn(move || {
            if let Some(mut stdin) = stdin_pipe {
                let _ = stdin.write_all(&payload_bytes);
                drop(stdin);
            }
        });
        let stdout_handle = scope.spawn(move || {
            stdout_pipe
                .map(|p| read_pipe_capped(p, MAX_COLD_OUTPUT_BYTES))
                .unwrap_or_default()
        });
        let stderr_handle = scope.spawn(move || {
            stderr_pipe
                .map(|p| read_pipe_capped(p, MAX_COLD_OUTPUT_BYTES))
                .unwrap_or_default()
        });

        let wait_res = loop {
            if state.shutdown.load(Ordering::Relaxed) {
                kill_pid_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                break Err((503, "worker is shutting down".to_string()));
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_pid_tree(child.id());
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err((
                            504,
                            format!("{} timed out after {timeout_secs}s", script_path.display()),
                        ));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => {
                    kill_pid_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err((500, format!("wait for python failed: {e}")));
                }
            }
        };

        let out = stdout_handle.join().unwrap_or_default();
        let err = stderr_handle.join().unwrap_or_default();
        (wait_res, out, err)
    });

    let exit_status = exit_status?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::sync::Arc;

    fn test_state() -> Arc<WorkerState> {
        WorkerState::new(Config {
            host: "127.0.0.1".into(),
            port: 0,
            token: "0123456789abcdef0123456789abcdef".into(),
            max_concurrent: 2,
            timeout_secs: 15,
            python_override: String::new(),
            ffmpeg_override: String::new(),
            auto_update: false,
            start_minimized: false,
        })
    }

    #[test]
    fn resolves_request_timeout_with_safe_clamping() {
        assert_eq!(resolve_request_timeout(None, 60), 60);
        assert_eq!(resolve_request_timeout(Some(25), 60), 25);
        assert_eq!(
            resolve_request_timeout(Some(1), 60),
            MIN_RENDER_TIMEOUT_SECS
        );
        assert_eq!(
            resolve_request_timeout(Some(9999), 60),
            MAX_RENDER_TIMEOUT_SECS
        );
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

        let mut p1 = json!({
            "op": "edit_image",
            "input_files": ["/etc/passwd"],
            "output_file": "out.png",
        });
        let err = prepare_payload_paths(&mut p1, &staged, &["output_file".into()], tmp.path())
            .unwrap_err();
        assert_eq!(err.0, 400);

        let mut p2 = json!({
            "op": "edit_image",
            "input_file": "@input:missing.png",
            "output_file": "out.png",
        });
        let err = prepare_payload_paths(&mut p2, &staged, &["output_file".into()], tmp.path())
            .unwrap_err();
        assert_eq!(err.0, 400);

        let mut p4 = json!({
            "op": "render_chart",
            "evil_path": "/tmp/pwn",
        });
        let err =
            prepare_payload_paths(&mut p4, &staged, &["evil_path".into()], tmp.path()).unwrap_err();
        assert_eq!(err.0, 400);

        let mut p5 = json!({
            "op": "render_chart",
            "output_file": r"C:\Users\victim\Desktop\pwn.png",
        });
        let err = prepare_payload_paths(&mut p5, &staged, &[], tmp.path()).unwrap_err();
        assert_eq!(err.0, 400);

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

    #[test]
    fn execute_cold_subprocess_handles_large_payload_and_noisy_stderr_without_deadlock() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("noisy.py");
        fs::write(
            &script,
            r#"
import json, sys
# Write >128 KiB to stderr BEFORE reading stdin (would deadlock if stdin wasn't concurrent)
sys.stderr.write("X" * (128 * 1024) + "\n")
sys.stderr.flush()
req = json.load(sys.stdin)
sys.stdout.write(json.dumps({"ok": True, "echo_len": len(req.get("blob", ""))}) + "\n")
sys.stdout.flush()
"#,
        )
        .unwrap();

        let state = test_state();
        let env = RuntimeEnv {
            python_exe: crate::test_python_exe(),
            scripts_dir: tmp.path().to_path_buf(),
            extra_path_dir: None,
            mujoco_version: "test".into(),
        };
        let big_blob = "a".repeat(256 * 1024);
        let res = execute_cold_subprocess(&state, &env, &script, &json!({ "blob": big_blob }), 10)
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["echo_len"], json!(256 * 1024));
    }

    #[test]
    fn execute_cold_subprocess_aborts_promptly_on_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("slow.py");
        fs::write(
            &script,
            "import sys, time\nsys.stdin.read()\ntime.sleep(30)\n",
        )
        .unwrap();

        let state = test_state();
        let env = RuntimeEnv {
            python_exe: crate::test_python_exe(),
            scripts_dir: tmp.path().to_path_buf(),
            extra_path_dir: None,
            mujoco_version: "test".into(),
        };

        let st = Arc::clone(&state);
        let started = Instant::now();
        let t = thread::spawn(move || execute_cold_subprocess(&st, &env, &script, &json!({}), 30));
        thread::sleep(Duration::from_millis(150));
        state.shutdown.store(true, Ordering::Relaxed);

        let err = t.join().unwrap().unwrap_err();
        assert_eq!(err.0, 503);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
