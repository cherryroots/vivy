//! Multi-threaded HTTP worker server implementing `/health` and `/run`.
//!
//! Speaks the exact same JSON protocol as `scripts/mujoco_remote_worker.py` and
//! `src/util/mujoco.rs`, plus returns HTTP 503 while paused or bootstrapping so
//! Vivy immediately falls back to local VPS rendering.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Local;
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::bootstrap::{RuntimeEnv, hidden_cmd};
use crate::config::{Config, MIN_TOKEN_LEN};
use crate::hot_pool::{HotPool, kill_pid_tree};
use crate::log;
use crate::scripts;

const MAX_BODY_BYTES: usize = 280 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HANDLER_THREADS: usize = 32;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_READ_DEADLINE: Duration = Duration::from_secs(90);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MIN_RENDER_TIMEOUT_SECS: u64 = 5;
const MAX_RENDER_TIMEOUT_SECS: u64 = 300;
const MAX_COLD_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_RECENT_JOBS: usize = 6;

/// Summary of one completed or failed render job for the tray's Recent Jobs submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRecord {
    pub script: String,
    pub ok: bool,
    pub elapsed_ms: u64,
    pub finished_at: String,
}

impl JobRecord {
    /// Short human-readable label for a system-tray menu row.
    #[allow(dead_code)]
    pub fn format_label(&self) -> String {
        let icon = if self.ok { "✓" } else { "✗" };
        let short_script = self.script.strip_suffix(".py").unwrap_or(&self.script);
        let duration = if self.elapsed_ms >= 1000 {
            format!("{:.1}s", self.elapsed_ms as f64 / 1000.0)
        } else {
            format!("{}ms", self.elapsed_ms)
        };
        format!("{icon} {short_script} ({duration}) · {}", self.finished_at)
    }
}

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

#[allow(dead_code)]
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
    recent_jobs: Mutex<VecDeque<JobRecord>>,
    semaphore: Semaphore,
    handler_slots: Arc<Semaphore>,
    server_stopped: (Mutex<bool>, Condvar),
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
            recent_jobs: Mutex::new(VecDeque::with_capacity(MAX_RECENT_JOBS)),
            semaphore: Semaphore::new(slots),
            handler_slots: Arc::new(Semaphore::new(MAX_HANDLER_THREADS)),
            server_stopped: (Mutex::new(false), Condvar::new()),
        })
    }

    pub fn record_job(&self, record: JobRecord) {
        let mut guard = self.recent_jobs.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_front(record);
        while guard.len() > MAX_RECENT_JOBS {
            guard.pop_back();
        }
    }

    #[allow(dead_code)]
    pub fn recent_jobs(&self) -> Vec<JobRecord> {
        let guard = self.recent_jobs.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().cloned().collect()
    }

    pub fn set_phase(&self, phase: WorkerPhase) {
        if let Ok(mut guard) = self.phase.write() {
            *guard = phase;
        }
    }

    /// Marks the HTTP server thread as exited so callers waiting before relaunch can proceed.
    pub fn mark_server_stopped(&self) {
        let (lock, cvar) = &self.server_stopped;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        cvar.notify_all();
    }

    /// Waits up to `timeout` for the HTTP server thread to finish and release its TCP port.
    #[allow(dead_code)]
    pub fn wait_server_stopped(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &self.server_stopped;
        let deadline = Instant::now() + timeout;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*stopped {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, wait_res) = cvar
                .wait_timeout(stopped, remaining)
                .unwrap_or_else(|e| e.into_inner());
            stopped = guard;
            if wait_res.timed_out() {
                return *stopped;
            }
        }
        true
    }

    /// Kill any warm/active Python worker processes when shutting down.
    #[allow(dead_code)]
    pub fn shutdown_pool(&self) {
        if let Ok(guard) = self.phase.read()
            && let WorkerPhase::Ready(rt) = &*guard
            && let Some(pool) = &rt.pool
        {
            pool.shutdown();
        }
    }

    /// Short status string for the system tray menu and tooltip.
    #[allow(dead_code)]
    pub fn status_summary(&self) -> (StatusKind, String) {
        let active = self.active_renders.load(Ordering::Relaxed);
        let done = self.completed_renders.load(Ordering::Relaxed);
        let failed = self.failed_renders.load(Ordering::Relaxed);
        if self.paused.load(Ordering::Relaxed) {
            if active > 0 {
                return (
                    StatusKind::Paused,
                    format!("Paused (finishing {active} active…)"),
                );
            }
            return (StatusKind::Paused, "Paused (VPS fallback active)".into());
        }
        let fail_suffix = if failed > 0 {
            format!(" · {failed} failed")
        } else {
            String::new()
        };
        match self.phase.read().ok().as_deref() {
            Some(WorkerPhase::Bootstrapping(msg)) => (StatusKind::Busy, msg.clone()),
            Some(WorkerPhase::Error(err)) => (StatusKind::Error, format!("Error: {err}")),
            Some(WorkerPhase::Ready(rt)) => {
                if active > 0 {
                    (
                        StatusKind::Busy,
                        format!("Rendering ({active} active · {done} done{fail_suffix})"),
                    )
                } else {
                    let noun = if done == 1 { "render" } else { "renders" };
                    (
                        StatusKind::Ready,
                        format!(
                            "Ready ({} · {}) · {done} {noun}{fail_suffix}",
                            rt.renderer, rt.encoder
                        ),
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

    fn try_acquire_owned(self: &Arc<Self>) -> Option<OwnedSemaphoreGuard> {
        let mut avail = self.available.lock().unwrap_or_else(|e| e.into_inner());
        if *avail == 0 {
            return None;
        }
        *avail -= 1;
        Some(OwnedSemaphoreGuard {
            sem: Arc::clone(self),
        })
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

struct OwnedSemaphoreGuard {
    sem: Arc<Semaphore>,
}

impl Drop for OwnedSemaphoreGuard {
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
    #[serde(default)]
    timeout_secs: Option<u64>,
}

struct ParsedHeaders {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

impl ParsedHeaders {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Bind and run the HTTP server until `state.shutdown` becomes `true`.
pub fn run_server(state: Arc<WorkerState>) -> Result<(), String> {
    struct StopSignal(Arc<WorkerState>);
    impl Drop for StopSignal {
        fn drop(&mut self) {
            self.0.mark_server_stopped();
        }
    }
    let _stop = StopSignal(Arc::clone(&state));

    let bind = state.config.bind_addr();
    let listener = TcpListener::bind(&bind).map_err(|e| format!("failed to bind {bind}: {e}"))?;
    log::info(&format!("HTTP worker listening on http://{bind}"));
    serve_loop(listener, state, BODY_READ_TIMEOUT);
    log::info("HTTP worker stopped");
    Ok(())
}

fn serve_loop(listener: TcpListener, state: Arc<WorkerState>, body_read_timeout: Duration) {
    let _ = listener.set_nonblocking(true);

    while !state.shutdown.load(Ordering::Relaxed) {
        let stream = match listener.accept() {
            Ok((stream, _addr)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(e) => {
                log::warn(&format!("HTTP accept error: {e}"));
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };

        // Accepted sockets on BSD/macOS may inherit O_NONBLOCK from the listener.
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(HEADER_READ_TIMEOUT));
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));

        let Some(permit) = state.handler_slots.try_acquire_owned() else {
            // Never block the accept loop waiting on a slow client to drain a 503 response.
            let mut s = stream;
            let _ = s.set_nonblocking(true);
            let _ = respond_json_best_effort(
                &mut s,
                503,
                &json!({ "ok": false, "error": "too many concurrent connections" }),
            );
            continue;
        };

        let st = Arc::clone(&state);
        thread::spawn(move || {
            let _permit = permit;
            handle_connection(st, stream, body_read_timeout);
        });
    }
}

fn read_http_headers(reader: &mut BufReader<TcpStream>) -> Result<ParsedHeaders, (u16, String)> {
    let mut total_bytes = 0usize;
    let mut request_line = String::new();
    let mut line_buf = Vec::new();

    // Read request line bounded by MAX_HEADER_BYTES.
    let n = read_line_bounded(reader, &mut line_buf, MAX_HEADER_BYTES)?;
    if n == 0 {
        return Err((400, "empty request".into()));
    }
    total_bytes += n;
    request_line.push_str(
        std::str::from_utf8(&line_buf)
            .map_err(|_| (400, "invalid UTF-8 in request line".to_string()))?
            .trim_end_matches(['\r', '\n']),
    );

    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Err((400, "malformed request line".into()));
    };
    let Some(path) = parts.next() else {
        return Err((400, "malformed request line".into()));
    };
    let Some(version) = parts.next() else {
        return Err((400, "malformed request line".into()));
    };
    if !version.starts_with("HTTP/1.") {
        return Err((400, "unsupported HTTP version".into()));
    }

    let mut headers = Vec::new();
    loop {
        line_buf.clear();
        let remaining = MAX_HEADER_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err((431, "request headers too large".into()));
        }
        let n = read_line_bounded(reader, &mut line_buf, remaining)?;
        if n == 0 {
            return Err((400, "unexpected EOF while reading headers".into()));
        }
        total_bytes += n;
        let line = std::str::from_utf8(&line_buf)
            .map_err(|_| (400, "invalid UTF-8 in header".to_string()))?
            .trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err((400, "malformed HTTP header".into()));
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }

    Ok(ParsedHeaders {
        method: method.to_string(),
        path: path.to_string(),
        headers,
    })
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, (u16, String)> {
    let mut read_total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok([]) => return Ok(read_total),
            Ok(data) => data,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err((408, "timed out reading request headers".into()));
            }
            Err(e) => return Err((400, format!("failed to read headers: {e}"))),
        };
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if read_total + take > max_bytes {
                return Err((431, "request headers too large".into()));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(read_total + take);
        }
        let take = available.len();
        if read_total + take > max_bytes {
            return Err((431, "request headers too large".into()));
        }
        buf.extend_from_slice(available);
        reader.consume(take);
        read_total += take;
    }
}

fn handle_connection(state: Arc<WorkerState>, stream: TcpStream, body_read_timeout: Duration) {
    let mut reader = BufReader::new(stream);
    let parsed = match read_http_headers(&mut reader) {
        Ok(p) => p,
        Err((status, msg)) => {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };

    if parsed.method == "GET" && parsed.path == "/health" {
        handle_health(&state, reader.get_mut());
        return;
    }

    if parsed.method == "POST" && parsed.path == "/run" {
        handle_run(&state, &parsed, &mut reader, body_read_timeout);
        return;
    }

    respond_json(
        reader.get_mut(),
        404,
        &json!({ "ok": false, "error": "not found" }),
    );
}

fn handle_health(state: &WorkerState, stream: &mut TcpStream) {
    if state.paused.load(Ordering::Relaxed) {
        respond_json(stream, 503, &json!({ "ok": false, "status": "paused" }));
        return;
    }

    match state.phase.read().ok().as_deref() {
        Some(WorkerPhase::Ready(rt)) => respond_json(
            stream,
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
                "failed": state.failed_renders.load(Ordering::Relaxed),
            }),
        ),
        Some(WorkerPhase::Bootstrapping(msg)) => respond_json(
            stream,
            503,
            &json!({ "ok": false, "status": "bootstrapping", "detail": msg }),
        ),
        Some(WorkerPhase::Error(err)) => respond_json(
            stream,
            503,
            &json!({ "ok": false, "status": "error", "error": err }),
        ),
        None => respond_json(
            stream,
            500,
            &json!({ "ok": false, "error": "internal error" }),
        ),
    }
}

fn read_body_with_timeout(
    reader: &mut BufReader<TcpStream>,
    parsed: &ParsedHeaders,
    read_timeout: Duration,
) -> Result<Vec<u8>, (u16, String)> {
    // Always enforce socket read timeout before reading the request body.
    reader
        .get_ref()
        .set_read_timeout(Some(read_timeout))
        .map_err(|e| (500, format!("set socket read timeout: {e}")))?;

    if parsed
        .header("Expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        let _ = reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = reader.get_mut().flush();
    }

    let is_chunked = parsed
        .header("Transfer-Encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let deadline = Instant::now() + BODY_READ_DEADLINE.max(read_timeout);

    if is_chunked {
        return read_chunked_body(reader, deadline);
    }

    let Some(cl_raw) = parsed.header("Content-Length") else {
        return Err((411, "Content-Length header required".into()));
    };
    let len: usize = cl_raw
        .parse()
        .map_err(|_| (400, "invalid Content-Length".to_string()))?;
    if len == 0 || len > MAX_BODY_BYTES {
        return Err((413, "payload too large or empty".into()));
    }

    let mut body = Vec::with_capacity(len.min(1024 * 1024));
    let mut remaining = len;
    let mut chunk = [0u8; 64 * 1024];
    while remaining > 0 {
        if Instant::now() >= deadline {
            return Err((408, "timed out reading request body".into()));
        }
        let want = remaining.min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => return Err((400, "unexpected EOF while reading request body".into())),
            Ok(n) => {
                body.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err((408, "timed out reading request body".into()));
            }
            Err(e) => return Err((400, format!("failed to read body: {e}"))),
        }
    }
    Ok(body)
}

fn read_chunked_body(
    reader: &mut BufReader<TcpStream>,
    deadline: Instant,
) -> Result<Vec<u8>, (u16, String)> {
    let mut body = Vec::new();
    let mut size_line = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return Err((408, "timed out reading request body".into()));
        }
        size_line.clear();
        let n = read_line_bounded(reader, &mut size_line, 128)?;
        if n == 0 {
            return Err((400, "unexpected EOF in chunked body".into()));
        }
        let line = std::str::from_utf8(&size_line)
            .map_err(|_| (400, "invalid chunk size line".to_string()))?
            .trim();
        let hex_part = line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| (400, "invalid chunk size".to_string()))?;
        if chunk_len == 0 {
            break;
        }
        if body.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err((413, "payload too large or empty".into()));
        }
        // Read chunk payload incrementally in bounded 64 KiB steps so an untrusted hex size
        // header cannot eagerly allocate 280 MiB before bytes arrive and `deadline` is enforced
        // across slow/trickling peers.
        let mut remaining = chunk_len;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            if Instant::now() >= deadline {
                return Err((408, "timed out reading request body".into()));
            }
            let want = remaining.min(buf.len());
            match reader.read(&mut buf[..want]) {
                Ok(0) => return Err((400, "unexpected EOF in chunked body".into())),
                Ok(n) => {
                    body.extend_from_slice(&buf[..n]);
                    remaining -= n;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err((408, "timed out reading request body".into()));
                }
                Err(e) => return Err((400, format!("failed to read chunked body: {e}"))),
            }
        }
        if Instant::now() >= deadline {
            return Err((408, "timed out reading request body".into()));
        }
        let mut crlf = [0u8; 2];
        if let Err(e) = reader.read_exact(&mut crlf) {
            if matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                return Err((408, "timed out reading request body".into()));
            }
            return Err((400, format!("failed to read chunk terminator: {e}")));
        }
        if crlf != *b"\r\n" {
            return Err((400, "invalid chunk terminator".into()));
        }
    }
    if body.is_empty() {
        return Err((413, "payload too large or empty".into()));
    }
    Ok(body)
}

fn handle_run(
    state: &WorkerState,
    parsed: &ParsedHeaders,
    reader: &mut BufReader<TcpStream>,
    body_read_timeout: Duration,
) {
    if !check_auth(parsed.header("Authorization"), &state.config.token) {
        respond_json(
            reader.get_mut(),
            401,
            &json!({ "ok": false, "error": "unauthorized" }),
        );
        return;
    }

    if state.paused.load(Ordering::Relaxed) {
        respond_json(
            reader.get_mut(),
            503,
            &json!({ "ok": false, "error": "worker is paused" }),
        );
        return;
    }

    let rt = match state.phase.read().ok().as_deref() {
        Some(WorkerPhase::Ready(rt)) => rt.clone(),
        Some(WorkerPhase::Bootstrapping(msg)) => {
            respond_json(
                reader.get_mut(),
                503,
                &json!({ "ok": false, "error": format!("worker still setting up: {msg}") }),
            );
            return;
        }
        Some(WorkerPhase::Error(err)) => {
            respond_json(
                reader.get_mut(),
                503,
                &json!({ "ok": false, "error": format!("worker setup error: {err}") }),
            );
            return;
        }
        None => {
            respond_json(
                reader.get_mut(),
                500,
                &json!({ "ok": false, "error": "internal error" }),
            );
            return;
        }
    };

    if let Some(cl_raw) = parsed.header("Content-Length") {
        match cl_raw.parse::<usize>() {
            Ok(len) if len == 0 || len > MAX_BODY_BYTES => {
                respond_json(
                    reader.get_mut(),
                    413,
                    &json!({ "ok": false, "error": "payload too large or empty" }),
                );
                return;
            }
            Ok(_) => {}
            Err(_) => {
                respond_json(
                    reader.get_mut(),
                    400,
                    &json!({ "ok": false, "error": "invalid Content-Length" }),
                );
                return;
            }
        }
    }

    // Acquire a concurrency slot before buffering up to MAX_BODY_BYTES in memory.
    let _permit = state.semaphore.acquire();

    let body_bytes = match read_body_with_timeout(reader, parsed, body_read_timeout) {
        Ok(bytes) => bytes,
        Err((status, msg)) => {
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": msg }),
            );
            return;
        }
    };

    let mut run_req: RunRequest = match serde_json::from_slice(&body_bytes) {
        Ok(parsed) => parsed,
        Err(e) => {
            respond_json(
                reader.get_mut(),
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
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": format!("script '{script_name}' not allowed") }),
        );
        return;
    }

    let script_path = rt.env.scripts_dir.join(&script_name);
    if !script_path.exists() {
        respond_json(
            reader.get_mut(),
            500,
            &json!({ "ok": false, "error": format!("missing script {script_name}") }),
        );
        return;
    }

    if !run_req.payload.is_object() {
        respond_json(
            reader.get_mut(),
            400,
            &json!({ "ok": false, "error": "payload must be a JSON object" }),
        );
        return;
    }

    let effective_timeout =
        resolve_request_timeout(run_req.timeout_secs, state.config.timeout_secs);

    struct ActiveRenderGuard<'a>(&'a AtomicUsize);
    impl Drop for ActiveRenderGuard<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }
    state.active_renders.fetch_add(1, Ordering::Relaxed);
    let _active_guard = ActiveRenderGuard(&state.active_renders);
    let started = Instant::now();
    log::info(&format!(
        "Starting render: {script_name} (timeout={effective_timeout}s)"
    ));

    let outcome = execute_script(
        &rt,
        &script_name,
        &script_path,
        &mut run_req,
        effective_timeout,
    );

    drop(_active_guard);
    let elapsed_ms = started.elapsed().as_millis();
    let finished_at = Local::now().format("%H:%M:%S").to_string();

    match outcome {
        Ok((result, files)) => {
            state.completed_renders.fetch_add(1, Ordering::Relaxed);
            state.record_job(JobRecord {
                script: script_name.clone(),
                ok: true,
                elapsed_ms: elapsed_ms.min(u128::from(u64::MAX)) as u64,
                finished_at,
            });
            log::info(&format!(
                "Finished {script_name} in {elapsed_ms}ms ({} output file(s))",
                files.len()
            ));
            respond_json(
                reader.get_mut(),
                200,
                &json!({ "ok": true, "result": result, "files": files }),
            );
        }
        Err((status, err)) => {
            state.failed_renders.fetch_add(1, Ordering::Relaxed);
            state.record_job(JobRecord {
                script: script_name.clone(),
                ok: false,
                elapsed_ms: elapsed_ms.min(u128::from(u64::MAX)) as u64,
                finished_at,
            });
            log::warn(&format!("Failed {script_name} in {elapsed_ms}ms: {err}"));
            respond_json(
                reader.get_mut(),
                status,
                &json!({ "ok": false, "error": err }),
            );
        }
    }
}

fn resolve_request_timeout(req_timeout: Option<u64>, config_default: u64) -> u64 {
    let max_t = config_default.max(MAX_RENDER_TIMEOUT_SECS);
    req_timeout
        .unwrap_or(config_default)
        .clamp(MIN_RENDER_TIMEOUT_SECS, max_t)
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

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&payload_bytes);
        drop(stdin);
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || {
        stdout_pipe
            .map(|p| read_pipe_capped(p, MAX_COLD_OUTPUT_BYTES))
            .unwrap_or_default()
    });
    let stderr_handle = thread::spawn(move || {
        stderr_pipe
            .map(|p| read_pipe_capped(p, MAX_COLD_OUTPUT_BYTES))
            .unwrap_or_default()
    });

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(MIN_RENDER_TIMEOUT_SECS));
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_pid_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err((
                        504,
                        format!("{} timed out after {timeout_secs}s", script_path.display()),
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                kill_pid_tree(child.id());
                let _ = child.kill();
                return Err((500, format!("wait for python failed: {e}")));
            }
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

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

fn respond_json(stream: &mut TcpStream, status: u16, body: &Value) {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status_reason(status),
        bytes.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&bytes);
    let _ = stream.flush();
}

/// Non-blocking best-effort JSON response for rejecting overflow connections on the accept loop.
fn respond_json_best_effort(stream: &mut TcpStream, status: u16, body: &Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let mut payload = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status_reason(status),
        bytes.len()
    )
    .into_bytes();
    payload.extend_from_slice(&bytes);
    let _ = stream.write(&payload)?;
    Ok(())
}

/// Verifies `Authorization: Bearer <token>` using constant-time comparison.
/// Always fails closed if `expected_token` has fewer than [`MIN_TOKEN_LEN`] (16)
/// non-whitespace characters.
fn check_auth(auth_header: Option<&str>, expected_token: &str) -> bool {
    let expected_token = expected_token.trim();
    if expected_token.len() < MIN_TOKEN_LEN {
        return false;
    }
    let Some(actual_str) = auth_header else {
        return false;
    };
    let expected = format!("Bearer {expected_token}");
    let actual = actual_str.as_bytes();
    let expect = expected.as_bytes();
    actual.len() == expect.len() && bool::from(actual.ct_eq(expect))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef";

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

    fn spawn_test_server(
        state: Arc<WorkerState>,
        body_timeout: Duration,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::clone(&state);
        let handle = thread::spawn(move || {
            serve_loop(listener, Arc::clone(&st), body_timeout);
            st.mark_server_stopped();
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn check_auth_fails_closed_for_empty_and_short_tokens() {
        assert!(!check_auth(None, ""));
        assert!(!check_auth(Some("Bearer "), ""));
        assert!(!check_auth(Some("Bearer    "), "   "));
        assert!(!check_auth(Some("Bearer short-token"), "short-token"));
        assert!(!check_auth(
            Some("Bearer 123456789012345"),
            "123456789012345"
        ));
        assert!(check_auth(
            Some("Bearer 1234567890123456"),
            "1234567890123456"
        ));
        assert!(!check_auth(
            Some("Bearer 1234567890123457"),
            "1234567890123456"
        ));
    }

    #[test]
    fn health_and_auth_endpoints() {
        let state = test_state(TEST_TOKEN);
        let (base, handle) = spawn_test_server(Arc::clone(&state), BODY_READ_TIMEOUT);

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
            .header("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .content_type("application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(json!({"script": "evil.py", "payload": {}}).to_string())
            .unwrap();
        assert_eq!(resp.status(), 400);

        state.shutdown.store(true, Ordering::Relaxed);
        assert!(state.wait_server_stopped(Duration::from_secs(5)));
        let _ = handle.join();
    }

    #[test]
    fn empty_token_server_rejects_run_requests() {
        let state = test_state("");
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
        let (base, handle) = spawn_test_server(Arc::clone(&state), BODY_READ_TIMEOUT);

        let resp = ureq::post(&format!("{base}/run"))
            .content_type("application/json")
            .config()
            .http_status_as_error(false)
            .build()
            .send(json!({"script": "mujoco_dice.py", "payload": {}}).to_string())
            .unwrap();
        assert_eq!(resp.status(), 401);

        state.shutdown.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    #[test]
    fn slow_request_body_hits_socket_read_timeout() {
        let state = test_state(TEST_TOKEN);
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
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::clone(&state);
        let handle = thread::spawn(move || serve_loop(listener, st, Duration::from_millis(300)));

        let mut sock = TcpStream::connect(addr).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let partial = format!(
            "POST /run HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TEST_TOKEN}\r\nContent-Length: 100\r\n\r\n{{\"script\":"
        );
        sock.write_all(partial.as_bytes()).unwrap();
        sock.flush().unwrap();

        let mut resp = String::new();
        let _ = sock.read_to_string(&mut resp);
        assert!(
            resp.starts_with("HTTP/1.1 408"),
            "expected 408 Request Timeout for stalled body, got: {resp:?}"
        );

        state.shutdown.store(true, Ordering::Relaxed);
        let _ = handle.join();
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

    #[test]
    fn recent_jobs_are_bounded_and_status_summary_reports_failed_and_draining_pause() {
        let state = test_state(TEST_TOKEN);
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

        state.completed_renders.store(3, Ordering::Relaxed);
        state.failed_renders.store(2, Ordering::Relaxed);
        let (kind, text) = state.status_summary();
        assert_eq!(kind, StatusKind::Ready);
        assert!(text.contains("3 renders · 2 failed"), "{text}");

        state.active_renders.store(1, Ordering::Relaxed);
        let (kind, text) = state.status_summary();
        assert_eq!(kind, StatusKind::Busy);
        assert!(text.contains("1 active · 3 done · 2 failed"), "{text}");

        state.paused.store(true, Ordering::Relaxed);
        let (kind, text) = state.status_summary();
        assert_eq!(kind, StatusKind::Paused);
        assert_eq!(text, "Paused (finishing 1 active…)");

        state.active_renders.store(0, Ordering::Relaxed);
        let (kind, text) = state.status_summary();
        assert_eq!(kind, StatusKind::Paused);
        assert_eq!(text, "Paused (VPS fallback active)");

        for i in 0..8u64 {
            state.record_job(JobRecord {
                script: format!("job_{i}.py"),
                ok: i % 2 == 0,
                elapsed_ms: 500 + i * 250,
                finished_at: format!("12:00:0{i}"),
            });
        }
        let recent = state.recent_jobs();
        assert_eq!(recent.len(), MAX_RECENT_JOBS);
        assert_eq!(recent[0].script, "job_7.py");
        assert_eq!(recent[5].script, "job_2.py");
        assert!(recent[0].format_label().starts_with("✗ job_7 (2.2s)"));
        assert!(recent[5].format_label().starts_with("✓ job_2 (1.0s)"));
    }

    #[test]
    fn chunked_body_rejects_oversized_header_and_bad_terminator_without_eager_alloc() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // Case 1: Declares a 280 MiB chunk (MAX_BODY_BYTES) and immediately closes socket.
        // Bounded incremental reading must return 400 EOF cleanly without allocating 280 MiB.
        let t1 = thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            let _ = s.write_all(b"11800000\r\n");
        });
        let (server_s, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(server_s);
        let err =
            read_chunked_body(&mut reader, Instant::now() + Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.0, 400);
        t1.join().unwrap();

        // Case 2: Valid small chunk followed by invalid terminator (`XX` instead of `\r\n`).
        let t2 = thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            let _ = s.write_all(b"4\r\ntestXX0\r\n\r\n");
        });
        let (server_s2, _) = listener.accept().unwrap();
        let mut reader2 = BufReader::new(server_s2);
        let err2 =
            read_chunked_body(&mut reader2, Instant::now() + Duration::from_secs(5)).unwrap_err();
        assert_eq!(err2.0, 400);
        assert!(err2.1.contains("terminator"));
        t2.join().unwrap();
    }
}
