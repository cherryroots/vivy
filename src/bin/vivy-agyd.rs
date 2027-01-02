//! `vivy-agyd`: dedicated isolated runner daemon for the bot owner's personal Antigravity CLI
//! (`agy`) on the VPS.
//!
//! Runs as its own OS user (`vivy-agy`, group `vivy`) and listens on a restricted Unix domain
//! socket (`/run/vivy-agy/agy.sock`, mode `0660`). Because `vivy.service` runs as a separate OS
//! user (`vivy`) and owns `/opt/vivy/.env` (`0600`) and `/opt/vivy/vivy.db` (`0600`), the
//! Antigravity agent can never read Vivy's Discord token, AI API keys, or database.
//!
//! Harness compliance (Antigravity Terms Section 6):
//! - Invokes the unmodified official `agy` CLI binary in headless mode (`agy -p --output-format json`).
//! - Antigravity owns its own agent loop, tools, skills, and OAuth credentials.
//! - Access is strictly gated to the single bot owner in `vivy` (no multi-user sharing).

#[path = "../util/agy_proto.rs"]
mod proto;
#[path = "../util/telemetry.rs"]
mod telemetry;

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{Instrument as _, info, info_span, warn};

use proto::{
    AgyRunRequest, AgyRunResponse, AgyUsage, DEFAULT_SOCKET_PATH, DaemonRequest, DaemonResponse,
    FileMeta, HealthInfo, MAX_CONTROL_FRAME_BYTES, MAX_INPUT_FILE_BYTES, MAX_OUTPUT_FILE_BYTES,
    MAX_OUTPUT_FILES, MAX_PAGE_BYTES, MAX_PAGE_FILES, MAX_TIMEOUT_SECS, MAX_TOTAL_INPUT_BYTES,
    MAX_TOTAL_OUTPUT_BYTES, MIN_TIMEOUT_SECS, read_frame, sanitize_rel_path,
    validate_conversation_id, validate_effort, write_frame,
};

const HEALTH_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_RESPONSE_CHARS: usize = 32_000;
const MAX_STDERR_CHARS: usize = 4_000;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const FRAME_READ_TIMEOUT: Duration = Duration::from_secs(30);
const INPUT_STREAM_TIMEOUT: Duration = Duration::from_secs(120);
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_INPUT_FILES: usize = 32;
const MAX_HTTP_CONNECTIONS: usize = 32;
const MAX_AGY_STDOUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_AGY_STDERR_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
struct DaemonConfig {
    socket_path: Option<PathBuf>,
    http_bind: Option<SocketAddr>,
    http_token: Option<String>,
    agy_bin: PathBuf,
    state_dir: PathBuf,
    max_concurrent: usize,
    default_model: Option<String>,
    default_effort: Option<String>,
    sandbox: bool,
}

impl DaemonConfig {
    fn from_env() -> Result<Self> {
        let env_str = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let env_usize = |k: &str, default: usize| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        };
        let sandbox = env_str("VIVY_AGY_SANDBOX")
            .map(|v| {
                !matches!(
                    v.to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "no"
                )
            })
            .unwrap_or(true);

        let http_bind = match env_str("VIVY_AGY_HTTP_BIND") {
            Some(raw) => Some(
                raw.parse::<SocketAddr>()
                    .with_context(|| format!("parsing VIVY_AGY_HTTP_BIND={raw:?} as ip:port"))?,
            ),
            None => None,
        };
        let http_token = env_str("VIVY_AGY_TOKEN").or_else(|| {
            let dir = env_str("CREDENTIALS_DIRECTORY")?;
            std::fs::read_to_string(Path::new(&dir).join("vivy_agy_token"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
        if http_bind.is_some() && http_token.as_deref().is_none_or(|t| t.len() < 16) {
            bail!(
                "VIVY_AGY_TOKEN (at least 16 chars) is required whenever VIVY_AGY_HTTP_BIND is set"
            );
        }

        let default_model = match env_str("VIVY_AGY_DEFAULT_MODEL") {
            Some(m) => Some(validate_model(&m)?.to_string()),
            None => None,
        };
        let default_effort = match env_str("VIVY_AGY_DEFAULT_EFFORT") {
            Some(e) => Some(validate_effort(&e)?.to_string()),
            None => None,
        };

        let socket_path = match env_str("VIVY_AGY_SOCKET") {
            Some(raw) if raw.eq_ignore_ascii_case("off") || raw.eq_ignore_ascii_case("none") => {
                None
            }
            Some(raw) => Some(PathBuf::from(raw)),
            None if http_bind.is_some() => None,
            None => Some(PathBuf::from(DEFAULT_SOCKET_PATH)),
        };

        if socket_path.is_none() && http_bind.is_none() {
            bail!("neither VIVY_AGY_SOCKET nor VIVY_AGY_HTTP_BIND is configured");
        }

        Ok(Self {
            socket_path,
            http_bind,
            http_token,
            agy_bin: PathBuf::from(
                env_str("VIVY_AGY_BIN")
                    .unwrap_or_else(|| "/home/vivy-agy/.local/bin/agy".to_string()),
            ),
            state_dir: PathBuf::from(
                env_str("VIVY_AGY_STATE_DIR").unwrap_or_else(|| "/var/lib/vivy-agy".to_string()),
            ),
            max_concurrent: env_usize("VIVY_AGY_MAX_CONCURRENT", 1).clamp(1, 4),
            default_model,
            default_effort,
            sandbox,
        })
    }

    fn workspace_dir(&self) -> PathBuf {
        self.state_dir.join("workspace")
    }

    fn jobs_dir(&self) -> PathBuf {
        self.state_dir.join("jobs")
    }
}

#[derive(Debug, Clone)]
struct CachedHealth {
    checked_at: Instant,
    agy_version: String,
    logged_in: bool,
}

struct DaemonState {
    cfg: DaemonConfig,
    sem: Arc<Semaphore>,
    http_conns: Arc<Semaphore>,
    active_jobs: AtomicUsize,
    next_job_id: AtomicU64,
    health_cache: Mutex<Option<CachedHealth>>,
}

struct JobDirGuard(PathBuf);

impl Drop for JobDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ActiveJobGuard<'a>(&'a AtomicUsize);

impl<'a> Drop for ActiveJobGuard<'a> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// JSON envelope printed by `agy -p ... --output-format json`.
#[derive(Debug, Deserialize)]
struct AgyCliJson {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    response: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    num_turns: u32,
    #[serde(default)]
    usage: Option<AgyUsage>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let _sentry_guard = telemetry::init_sentry("vivy-agyd");
    telemetry::init_daemon_tracing();

    let cfg = DaemonConfig::from_env()?;
    std::fs::create_dir_all(cfg.workspace_dir())
        .with_context(|| format!("creating {}", cfg.workspace_dir().display()))?;
    std::fs::create_dir_all(cfg.jobs_dir())
        .with_context(|| format!("creating {}", cfg.jobs_dir().display()))?;
    cleanup_stale_jobs(&cfg.jobs_dir());

    let unix_listener = if let Some(ref sock) = cfg.socket_path {
        if let Some(parent) = sock.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating socket parent {}", parent.display()))?;
        }
        if sock.exists() {
            let _ = std::fs::remove_file(sock);
        }
        let listener = UnixListener::bind(sock)
            .with_context(|| format!("binding Unix socket {}", sock.display()))?;
        std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o660))
            .with_context(|| format!("chmod 0660 {}", sock.display()))?;
        info!(socket = %sock.display(), "vivy-agyd Unix listener ready");
        Some(listener)
    } else {
        None
    };

    let http_listener = if let Some(addr) = cfg.http_bind {
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding HTTP listener on {addr}"))?;
        info!(http = %addr, "vivy-agyd authenticated HTTP listener ready");
        Some(listener)
    } else {
        None
    };

    info!(
        agy_bin = %cfg.agy_bin.display(),
        workspace = %cfg.workspace_dir().display(),
        max_concurrent = cfg.max_concurrent,
        sandbox = cfg.sandbox,
        "vivy-agyd started"
    );

    let state = Arc::new(DaemonState {
        sem: Arc::new(Semaphore::new(cfg.max_concurrent)),
        http_conns: Arc::new(Semaphore::new(MAX_HTTP_CONNECTIONS)),
        cfg,
        active_jobs: AtomicUsize::new(0),
        next_job_id: AtomicU64::new(1),
        health_cache: Mutex::new(None),
    });

    let unix_task = unix_listener.map(|listener| {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let st = st.clone();
                        tokio::spawn(async move {
                            if let Err(err) = handle_unix_connection(st, stream).await {
                                warn!("vivy-agyd Unix client error: {err:#}");
                            }
                        });
                    }
                    Err(err) => warn!("Unix accept error: {err:#}"),
                }
            }
        })
    });

    let http_task = http_listener.map(|listener| {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, peer)) => {
                        let Ok(conn_permit) = st.http_conns.clone().try_acquire_owned() else {
                            warn!(%peer, "vivy-agyd HTTP connection limit reached; dropping client");
                            drop(stream);
                            continue;
                        };
                        let st = st.clone();
                        tokio::spawn(async move {
                            let _permit = conn_permit;
                            if let Err(err) = handle_http_connection(st, stream).await {
                                warn!(%peer, "vivy-agyd HTTP client error: {err:#}");
                            }
                        });
                    }
                    Err(err) => warn!("HTTP accept error: {err:#}"),
                }
            }
        })
    });

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("SIGINT received, shutting down vivy-agyd");
        }
        _ = async {
            if let Some(sig) = sigterm.as_mut() {
                sig.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {
            info!("SIGTERM received, shutting down vivy-agyd");
        }
    }
    if let Some(t) = unix_task {
        t.abort();
    }
    if let Some(t) = http_task {
        t.abort();
    }
    if let Some(ref sock) = state.cfg.socket_path {
        let _ = std::fs::remove_file(sock);
    }
    Ok(())
}

fn cleanup_stale_jobs(jobs_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(jobs_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let _ = std::fs::remove_dir_all(entry.path());
    }
}

async fn handle_unix_connection(state: Arc<DaemonState>, mut stream: UnixStream) -> Result<()> {
    let req: DaemonRequest =
        match tokio::time::timeout(FRAME_READ_TIMEOUT, read_frame(&mut stream)).await {
            Ok(Ok(r)) => r,
            Ok(Err(err)) => {
                let _ = write_frame(
                    &mut stream,
                    &DaemonResponse::Error {
                        message: format!("invalid request: {err:#}"),
                    },
                )
                .await;
                return Ok(());
            }
            Err(_) => {
                let _ = write_frame(
                    &mut stream,
                    &DaemonResponse::Error {
                        message: "timed out reading request frame".to_string(),
                    },
                )
                .await;
                return Ok(());
            }
        };

    match req {
        DaemonRequest::Health => {
            let info = check_health(&state).await;
            write_frame(&mut stream, &DaemonResponse::Health(info)).await?;
            stream.flush().await?;
        }
        DaemonRequest::Run(run_req) => match execute_run(&state, &mut stream, run_req).await {
            Ok((resp, out_payloads, page_payloads)) => {
                write_frame(&mut stream, &DaemonResponse::Run(resp)).await?;
                for bytes in out_payloads {
                    stream.write_all(&bytes).await?;
                }
                for bytes in page_payloads {
                    stream.write_all(&bytes).await?;
                }
                stream.flush().await?;
            }
            Err(err) => {
                let _ = write_frame(
                    &mut stream,
                    &DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                )
                .await;
                let _ = stream.flush().await;
            }
        },
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum HeaderReadOutcome {
    Eof,
    TooLarge,
    Lines(Vec<String>),
}

/// Reads HTTP request headers strictly capped at `max_bytes` before line splitting so an
/// unauthenticated client sending gigabytes without `\n` cannot OOM the daemon.
async fn read_http_headers_bounded<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
    timeout: Duration,
) -> Result<HeaderReadOutcome> {
    let mut raw = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let buf = tokio::time::timeout_at(deadline, reader.fill_buf())
            .await
            .context("timed out reading HTTP headers")??;
        if buf.is_empty() {
            if raw.is_empty() {
                return Ok(HeaderReadOutcome::Eof);
            }
            break;
        }
        let mut consumed = 0usize;
        let mut done = false;
        for &b in buf {
            consumed += 1;
            raw.push(b);
            if raw.len() > max_bytes {
                reader.consume(consumed);
                return Ok(HeaderReadOutcome::TooLarge);
            }
            if raw.ends_with(b"\r\n\r\n")
                || raw.ends_with(b"\n\n")
                || raw.ends_with(b"\r\n\n")
                || raw.ends_with(b"\n\r\n")
            {
                done = true;
                break;
            }
        }
        reader.consume(consumed);
        if done {
            break;
        }
    }
    let text = std::str::from_utf8(&raw).context("HTTP headers are not valid UTF-8")?;
    let lines: Vec<String> = text
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .take_while(|l| !l.is_empty())
        .collect();
    Ok(HeaderReadOutcome::Lines(lines))
}

async fn handle_http_connection(state: Arc<DaemonState>, stream: TcpStream) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let header_lines =
        match read_http_headers_bounded(&mut reader, MAX_HTTP_HEADER_BYTES, HTTP_HEADER_TIMEOUT)
            .await?
        {
            HeaderReadOutcome::Eof => return Ok(()),
            HeaderReadOutcome::TooLarge => {
                write_http_text(
                    reader.get_mut(),
                    431,
                    "Headers Too Large",
                    "headers too large",
                )
                .await?;
                return Ok(());
            }
            HeaderReadOutcome::Lines(lines) => lines,
        };

    let Some(request_line) = header_lines.first() else {
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut auth_header: Option<String> = None;
    let mut content_length: Option<u64> = None;
    let mut http_request_id: Option<String> = None;
    for line in header_lines.iter().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let k_low = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            if k_low == "authorization" {
                auth_header = Some(v_trim.to_string());
            } else if k_low == "x-request-id" {
                if let Some(sanitized) = sanitize_request_id(v_trim) {
                    http_request_id = Some(sanitized);
                }
            } else if k_low == "content-length" {
                let parsed = match v_trim.parse::<u64>() {
                    Ok(n) => n,
                    Err(_) => {
                        write_http_text(
                            reader.get_mut(),
                            400,
                            "Bad Request",
                            "invalid Content-Length",
                        )
                        .await?;
                        return Ok(());
                    }
                };
                content_length = Some(parsed);
            }
        }
    }

    let expected = state.cfg.http_token.as_deref().unwrap_or_default();
    let provided = auth_header
        .as_deref()
        .and_then(|h| {
            h.strip_prefix("Bearer ")
                .or_else(|| h.strip_prefix("bearer "))
        })
        .unwrap_or_default();
    if expected.is_empty() || !constant_time_eq(expected.as_bytes(), provided.as_bytes()) {
        write_http_text(reader.get_mut(), 401, "Unauthorized", "unauthorized").await?;
        return Ok(());
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/health") => {
            let info = check_health(&state).await;
            let body = serde_json::to_vec(&info)?;
            write_http_bytes(reader.get_mut(), 200, "OK", "application/json", &body).await?;
        }
        ("POST", "/run") => {
            let max_body = MAX_TOTAL_INPUT_BYTES + MAX_CONTROL_FRAME_BYTES as u64;
            let content_length = content_length.unwrap_or(0);
            if content_length == 0 || content_length > max_body {
                write_http_text(
                    reader.get_mut(),
                    413,
                    "Payload Too Large",
                    "invalid or oversized Content-Length",
                )
                .await?;
                return Ok(());
            }
            let mut limited = reader.take(content_length);
            let mut req = match tokio::time::timeout(
                FRAME_READ_TIMEOUT,
                read_frame::<_, DaemonRequest>(&mut limited),
            )
            .await
            {
                Ok(Ok(DaemonRequest::Run(r))) => r,
                Ok(Ok(_)) => {
                    let mut stream = limited.into_inner().into_inner();
                    write_http_text(&mut stream, 400, "Bad Request", "expected Run request")
                        .await?;
                    return Ok(());
                }
                Ok(Err(err)) => {
                    let mut stream = limited.into_inner().into_inner();
                    write_http_text(
                        &mut stream,
                        400,
                        "Bad Request",
                        &format!("invalid request frame: {err:#}"),
                    )
                    .await?;
                    return Ok(());
                }
                Err(_) => {
                    let mut stream = limited.into_inner().into_inner();
                    write_http_text(
                        &mut stream,
                        408,
                        "Request Timeout",
                        "timed out reading request frame",
                    )
                    .await?;
                    return Ok(());
                }
            };
            req.request_id = req
                .request_id
                .as_deref()
                .and_then(sanitize_request_id)
                .or_else(|| http_request_id.clone());
            let echo_req_id = req.request_id.clone();

            let run_result = execute_run(&state, &mut limited, req).await;
            let mut stream = limited.into_inner().into_inner();
            match run_result {
                Ok((resp, out_payloads, page_payloads)) => {
                    let mut frame_buf = Vec::new();
                    write_frame(&mut frame_buf, &DaemonResponse::Run(resp)).await?;
                    let total_len: usize = frame_buf.len()
                        + out_payloads.iter().map(Vec::len).sum::<usize>()
                        + page_payloads.iter().map(Vec::len).sum::<usize>();
                    let req_id_hdr = echo_req_id
                        .as_deref()
                        .map(|id| format!("X-Request-Id: {id}\r\n"))
                        .unwrap_or_default();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {total_len}\r\n{req_id_hdr}Connection: close\r\n\r\n"
                    );
                    tokio::time::timeout(HTTP_WRITE_TIMEOUT, async {
                        stream.write_all(head.as_bytes()).await?;
                        stream.write_all(&frame_buf).await?;
                        for bytes in out_payloads {
                            stream.write_all(&bytes).await?;
                        }
                        for bytes in page_payloads {
                            stream.write_all(&bytes).await?;
                        }
                        stream.flush().await
                    })
                    .await
                    .context("timed out writing HTTP run response")??;
                }
                Err(err) => {
                    let mut frame_buf = Vec::new();
                    write_frame(
                        &mut frame_buf,
                        &DaemonResponse::Error {
                            message: format!("{err:#}"),
                        },
                    )
                    .await?;
                    write_http_bytes_with_request_id(
                        &mut stream,
                        200,
                        "OK",
                        "application/octet-stream",
                        echo_req_id.as_deref(),
                        &frame_buf,
                    )
                    .await?;
                }
            }
        }
        _ => {
            write_http_text(reader.get_mut(), 404, "Not Found", "not found").await?;
        }
    }
    Ok(())
}

fn sanitize_request_id(raw: &str) -> Option<String> {
    let sanitized: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    (!sanitized.is_empty()).then_some(sanitized)
}

async fn write_http_text(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    body: &str,
) -> Result<()> {
    write_http_bytes(
        stream,
        code,
        reason,
        "text/plain; charset=utf-8",
        body.as_bytes(),
    )
    .await
}

async fn write_http_bytes(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    write_http_bytes_with_request_id(stream, code, reason, content_type, None, body).await
}

async fn write_http_bytes_with_request_id(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    content_type: &str,
    request_id: Option<&str>,
    body: &[u8],
) -> Result<()> {
    let req_id_hdr = request_id
        .and_then(sanitize_request_id)
        .map(|id| format!("X-Request-Id: {id}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{req_id_hdr}Connection: close\r\n\r\n",
        body.len()
    );
    tokio::time::timeout(HTTP_WRITE_TIMEOUT, async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body).await?;
        stream.flush().await
    })
    .await
    .context("timed out writing HTTP response")??;
    Ok(())
}

/// Non-short-circuiting constant-time byte slice comparison that avoids early length returns.
fn constant_time_eq(expected: &[u8], provided: &[u8]) -> bool {
    let len_diff = expected.len() ^ provided.len();
    let max_len = expected.len().max(provided.len());
    let mut diff = 0u8;
    for i in 0..max_len {
        let x = if i < expected.len() { expected[i] } else { 0 };
        let y = if i < provided.len() { provided[i] } else { 0 };
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0 && std::hint::black_box(len_diff) == 0
}

/// Validates a model slug passed via `--model` against `[A-Za-z0-9._:/-]+` without a leading `-`.
fn validate_model(raw: &str) -> Result<&str> {
    let m = raw.trim();
    if m.is_empty() || m.len() > 128 {
        bail!("model must be 1–128 characters");
    }
    if m.starts_with('-') {
        bail!("model cannot start with '-'");
    }
    if !m
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        bail!("model contains invalid characters");
    }
    Ok(m)
}

async fn check_health(state: &DaemonState) -> HealthInfo {
    let cached = state
        .health_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let (agy_version, logged_in) = match cached {
        Some(c) if c.checked_at.elapsed() < HEALTH_CACHE_TTL => (c.agy_version, c.logged_in),
        _ => {
            let version = probe_agy_version(&state.cfg.agy_bin).await;
            let logged_in = probe_agy_login(&state.cfg.agy_bin).await;
            *state.health_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedHealth {
                checked_at: Instant::now(),
                agy_version: version.clone(),
                logged_in,
            });
            (version, logged_in)
        }
    };

    let workspace = state.cfg.workspace_dir();
    let workspace_bytes = tokio::task::spawn_blocking(move || dir_size_no_symlinks(&workspace))
        .await
        .unwrap_or(0);

    HealthInfo {
        agy_version,
        logged_in,
        active_jobs: state.active_jobs.load(Ordering::SeqCst),
        max_concurrent: state.cfg.max_concurrent,
        workspace_bytes,
    }
}

async fn probe_agy_version(bin: &Path) -> String {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(bin)
            .arg("--version")
            .env_remove("VIVY_AGY_TOKEN")
            .env_remove("CREDENTIALS_DIRECTORY")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match out {
        Ok(Ok(o)) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if text.is_empty() {
                "unknown".to_string()
            } else {
                text
            }
        }
        _ => "missing".to_string(),
    }
}

async fn probe_agy_login(bin: &Path) -> bool {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(bin)
            .args(["login", "--status"])
            .env_remove("VIVY_AGY_TOKEN")
            .env_remove("CREDENTIALS_DIRECTORY")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    matches!(out, Ok(Ok(o)) if o.status.success())
}

async fn execute_run<R: AsyncRead + Unpin>(
    state: &DaemonState,
    stream: &mut R,
    req: AgyRunRequest,
) -> Result<(AgyRunResponse, Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    let prompt = req.prompt.trim();
    if prompt.is_empty() {
        bail!("task prompt cannot be empty");
    }
    let timeout_secs = req.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);
    if let Some(id) = req.resume_conversation_id.as_deref() {
        validate_conversation_id(id)?;
    }
    if let Some(effort) = req.effort.as_deref() {
        validate_effort(effort)?;
    }
    if let Some(model) = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        validate_model(model)?;
    }

    // Validate input file metadata before acquiring resources or reading bytes.
    if req.inputs.len() > MAX_INPUT_FILES {
        bail!(
            "too many staged inputs ({}, max {MAX_INPUT_FILES})",
            req.inputs.len()
        );
    }
    let mut total_in: u64 = 0;
    let mut clean_inputs: Vec<(PathBuf, u64)> = Vec::with_capacity(req.inputs.len());
    for meta in &req.inputs {
        let rel = sanitize_rel_path(&meta.path)?;
        if meta.size > MAX_INPUT_FILE_BYTES {
            bail!("staged input '{}' exceeds size limit", meta.path);
        }
        total_in = total_in.saturating_add(meta.size);
        if total_in > MAX_TOTAL_INPUT_BYTES {
            bail!("total staged inputs exceed size limit");
        }
        clean_inputs.push((rel, meta.size));
    }

    // Acquire execution slot BEFORE creating job directories or writing staged inputs to disk,
    // so rejected bursts cannot fill disk space while a task is already running.
    let _permit = match tokio::time::timeout(
        Duration::from_secs(10),
        state.sem.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => permit,
        _ => bail!(
            "Antigravity worker is already busy running another task (max_concurrent = {}). Try again shortly.",
            state.cfg.max_concurrent
        ),
    };
    state.active_jobs.fetch_add(1, Ordering::SeqCst);
    let _active_guard = ActiveJobGuard(&state.active_jobs);

    let job_num = state.next_job_id.fetch_add(1, Ordering::SeqCst);
    let req_id = req
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("job-{job_num}"));
    let span = info_span!("agy_run", %req_id, job = job_num);
    async move {
        let job_dir = state
            .cfg
            .jobs_dir()
            .join(format!("job-{}-{job_num}", std::process::id()));
        let inputs_dir = job_dir.join("inputs");
        let out_dir = job_dir.join("out");
        let page_dir = out_dir.join("page");
        std::fs::create_dir_all(&inputs_dir)?;
        if req.expect_page {
            std::fs::create_dir_all(&page_dir)?;
        } else {
            std::fs::create_dir_all(&out_dir)?;
        }
        let _job_guard = JobDirGuard(job_dir.clone());

        let staging_deadline = tokio::time::Instant::now() + INPUT_STREAM_TIMEOUT;
        let mut staged_names = Vec::with_capacity(clean_inputs.len());
        for (rel, size) in clean_inputs {
            let dest = inputs_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let mut file = tokio::fs::File::create(&dest).await?;
            let mut limited = stream.take(size);
            let copied =
                tokio::time::timeout_at(staging_deadline, tokio::io::copy(&mut limited, &mut file))
                    .await
                    .with_context(|| format!("timed out streaming input '{}'", rel.display()))??;
            if copied != size {
                bail!(
                    "unexpected EOF while streaming input '{}' ({copied}/{size} bytes)",
                    rel.display()
                );
            }
            staged_names.push(rel.to_string_lossy().into_owned());
        }

        let full_prompt = build_worker_prompt(
            prompt,
            &state.cfg.workspace_dir(),
            &inputs_dir,
            &out_dir,
            &page_dir,
            &staged_names,
            req.expect_page,
        );

        let mut cmd = Command::new(&state.cfg.agy_bin);
        cmd.arg("-p")
            .arg(&full_prompt)
            .arg("--output-format")
            .arg("json")
            .arg("--print-timeout")
            .arg(format!("{timeout_secs}s"))
            .arg("--mode")
            .arg("auto")
            .arg("--add-dir")
            .arg(&job_dir)
            .current_dir(state.cfg.workspace_dir())
            .env_remove("VIVY_AGY_TOKEN")
            .env_remove("CREDENTIALS_DIRECTORY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        if state.cfg.sandbox {
            cmd.arg("--sandbox");
        }
        let model = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(state.cfg.default_model.as_deref());
        if let Some(m) = model {
            let validated = validate_model(m)?;
            cmd.arg("--model").arg(validated);
        }
        let effort = req
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(state.cfg.default_effort.as_deref());
        if let Some(e) = effort {
            cmd.arg("--effort").arg(e);
        }
        if let Some(conv) = req.resume_conversation_id.as_deref() {
            cmd.arg("--conversation").arg(conv.trim());
        }

        info!(
            job = job_num,
            timeout_secs,
            inputs = staged_names.len(),
            expect_page = req.expect_page,
            resumed = req.resume_conversation_id.is_some(),
            "starting agy headless task"
        );

        let started = Instant::now();
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning {}", state.cfg.agy_bin.display()))?;
        let mut pg_guard = ProcessGroupGuard(child.id());
        let stdout_pipe = child.stdout.take().context("missing agy stdout")?;
        let stderr_pipe = child.stderr.take().context("missing agy stderr")?;
        let stdout_task = tokio::spawn(read_capped(stdout_pipe, MAX_AGY_STDOUT_BYTES));
        let stderr_task = tokio::spawn(read_capped(stderr_pipe, MAX_AGY_STDERR_BYTES));

        let wait_limit = Duration::from_secs(timeout_secs + 15);
        let exit_status = match tokio::time::timeout(wait_limit, child.wait()).await {
            Ok(res) => res.context("waiting for agy process")?,
            Err(_) => {
                warn!(
                    job = job_num,
                    timeout_secs, "agy task hit hard timeout; killing process group"
                );
                pg_guard.kill_now();
                let _ = child.kill().await;
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                stdout_task.abort();
                stderr_task.abort();
                return Ok((
                    AgyRunResponse {
                        status: "TIMEOUT".to_string(),
                        response: String::new(),
                        error: Some(format!("Antigravity task timed out after {timeout_secs}s.")),
                        conversation_id: String::new(),
                        duration_ms: started.elapsed().as_millis() as u64,
                        num_turns: 0,
                        usage: None,
                        output_files: Vec::new(),
                        page_files: Vec::new(),
                    },
                    Vec::new(),
                    Vec::new(),
                ));
            }
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        // Drain stdout/stderr with a bounded timeout, then unconditionally reap any surviving
        // process-group descendants so detached children can neither hold stdio pipes open
        // forever (deadlocking `state.sem`) nor mutate `out/` during `collect_walk`.
        let mut stdout_task = stdout_task;
        let mut stderr_task = stderr_task;
        let drain = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, async {
            tokio::join!(&mut stdout_task, &mut stderr_task)
        })
        .await;
        pg_guard.kill_now();
        let (stdout_bytes, stderr_bytes) = match drain {
            Ok((out_res, err_res)) => (out_res.unwrap_or_default(), err_res.unwrap_or_default()),
            Err(_) => {
                warn!(
                    job = job_num,
                    "agy stdout/stderr pipes stayed open after exit; terminated process group"
                );
                // After killing the process group, give the tasks a brief moment to deliver any
                // already-buffered stdout/stderr bytes before aborting.
                match tokio::time::timeout(Duration::from_secs(1), async {
                    tokio::join!(&mut stdout_task, &mut stderr_task)
                })
                .await
                {
                    Ok((out_res, err_res)) => {
                        (out_res.unwrap_or_default(), err_res.unwrap_or_default())
                    }
                    Err(_) => {
                        stdout_task.abort();
                        stderr_task.abort();
                        (Vec::new(), Vec::new())
                    }
                }
            }
        };

        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let parsed = parse_agy_json(&stdout);

        let (status, response, error, conversation_id, num_turns, usage) = match parsed {
            Some(env) => {
                let status = if env.status.is_empty() {
                    if exit_status.success() {
                        "SUCCESS".to_string()
                    } else {
                        "ERROR".to_string()
                    }
                } else {
                    env.status
                };
                let error = env.error.filter(|s| !s.trim().is_empty()).or_else(|| {
                    if status != "SUCCESS" && !stderr.trim().is_empty() {
                        Some(truncate_chars(stderr.trim(), MAX_STDERR_CHARS))
                    } else {
                        None
                    }
                });
                (
                    status,
                    truncate_chars(env.response.trim(), MAX_RESPONSE_CHARS),
                    error,
                    env.conversation_id,
                    env.num_turns,
                    env.usage,
                )
            }
            None => {
                let status = if exit_status.success() {
                    "SUCCESS".to_string()
                } else {
                    "ERROR".to_string()
                };
                let err_msg = if !exit_status.success() {
                    let msg = if !stderr.trim().is_empty() {
                        stderr.trim()
                    } else {
                        stdout.trim()
                    };
                    Some(truncate_chars(
                        if msg.is_empty() {
                            "agy exited with non-zero status"
                        } else {
                            msg
                        },
                        MAX_STDERR_CHARS,
                    ))
                } else {
                    None
                };
                (
                    status,
                    truncate_chars(stdout.trim(), MAX_RESPONSE_CHARS),
                    err_msg,
                    String::new(),
                    0,
                    None,
                )
            }
        };

        // Refresh cached login flag if auth failed so `/status` reflects it immediately.
        if error
            .as_deref()
            .is_some_and(|e| e.to_ascii_lowercase().contains("authentication"))
        {
            *state.health_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }

        let out_dir_clone = out_dir.clone();
        let page_dir_clone = page_dir.clone();
        let expect_page = req.expect_page;
        let (out_collected, page_collected) = tokio::task::spawn_blocking(move || {
            let out_files = collect_files_no_symlinks(
                &out_dir_clone,
                Some(Path::new("page")),
                MAX_OUTPUT_FILES,
                MAX_OUTPUT_FILE_BYTES,
                MAX_TOTAL_OUTPUT_BYTES,
            );
            let page_files = if expect_page {
                collect_files_no_symlinks(
                    &page_dir_clone,
                    None,
                    MAX_PAGE_FILES,
                    MAX_PAGE_BYTES,
                    MAX_PAGE_BYTES,
                )
            } else {
                Vec::new()
            };
            (out_files, page_files)
        })
        .await
        .context("collecting agy output files")?;

        let mut output_metas = Vec::with_capacity(out_collected.len());
        let mut output_payloads = Vec::with_capacity(out_collected.len());
        for (path, bytes) in out_collected {
            output_metas.push(FileMeta {
                path,
                size: bytes.len() as u64,
            });
            output_payloads.push(bytes);
        }

        let mut page_metas = Vec::with_capacity(page_collected.len());
        let mut page_payloads = Vec::with_capacity(page_collected.len());
        for (path, bytes) in page_collected {
            page_metas.push(FileMeta {
                path,
                size: bytes.len() as u64,
            });
            page_payloads.push(bytes);
        }

        info!(
            job = job_num,
            status = %status,
            ms = duration_ms,
            turns = num_turns,
            out_files = output_metas.len(),
            page_files = page_metas.len(),
            "agy headless task finished"
        );

        Ok((
            AgyRunResponse {
                status,
                response,
                error,
                conversation_id,
                duration_ms,
                num_turns,
                usage,
                output_files: output_metas,
                page_files: page_metas,
            },
            output_payloads,
            page_payloads,
        ))
    }
    .instrument(span)
    .await
}

fn build_worker_prompt(
    user_task: &str,
    workspace_dir: &Path,
    inputs_dir: &Path,
    out_dir: &Path,
    page_dir: &Path,
    staged_names: &[String],
    expect_page: bool,
) -> String {
    let mut header = format!(
        "[Vivy Owner Worker Job]\n\
         - Persistent workspace (cwd): `{}`\n\
         - Output files to attach to Discord (up to {MAX_OUTPUT_FILES} files): `{}`\n",
        workspace_dir.display(),
        out_dir.display(),
    );
    if expect_page {
        header.push_str(&format!(
            "- Static web page bundle for pages.kirei.moe (must include `index.html`): `{}`\n",
            page_dir.display()
        ));
    }
    if staged_names.is_empty() {
        header.push_str("- Staged input files: none\n");
    } else {
        header.push_str(&format!(
            "- Staged input files (Discord attachments & workspace files) in `{}`: {}\n",
            inputs_dir.display(),
            staged_names.join(", ")
        ));
    }
    if expect_page {
        header.push_str(
            "- This task expects a self-contained static web page written to `<page_dir>/index.html` \
             (use locally vendored `/vendor/...` assets; no external CDNs or `fetch()`).\n",
        );
    }
    header.push_str("\nTask:\n");
    header.push_str(user_task);
    header
}

/// Kills an entire Unix process group on timeout or cancellation so orphaned helpers (e.g.
/// Chromium/ffmpeg spawned by `agy`) never linger after a timed-out job.
struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn kill_now(&mut self) {
        if let Some(pid) = self.0.take() {
            kill_process_group(pid);
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn killpg(pgrp: i32, sig: i32) -> i32;
        }
        if let Ok(pgid) = i32::try_from(pid)
            && pgid > 0
        {
            // SIGKILL = 9 across POSIX/Linux/macOS.
            // SAFETY: `pgid` was created as the leader of a new process group via `process_group(0)`.
            unsafe {
                let _ = killpg(pgid, 9);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Reads up to `limit` bytes from `reader`, draining any excess so the child never stalls on a
/// full pipe while bounding memory usage.
async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < limit {
                    let take = (limit - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    out
}

/// Parses the JSON object from `agy --output-format json`, tolerating any stray leading
/// non-JSON lines before the final JSON line.
fn parse_agy_json(stdout: &str) -> Option<AgyCliJson> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = serde_json::from_str::<AgyCliJson>(trimmed) {
        return Some(parsed);
    }
    // Fallback: scan lines from the bottom for a JSON object.
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if line.starts_with('{')
            && line.ends_with('}')
            && let Ok(parsed) = serde_json::from_str::<AgyCliJson>(line)
        {
            return Some(parsed);
        }
    }
    None
}

/// Recursively collects regular files under `root` without following any symlinks.
fn collect_files_no_symlinks(
    root: &Path,
    skip_top_dir: Option<&Path>,
    max_files: usize,
    max_single: u64,
    max_total: u64,
) -> Vec<(String, Vec<u8>)> {
    let mut results = Vec::new();
    let mut total_bytes: u64 = 0;
    collect_walk(
        root,
        root,
        skip_top_dir,
        max_files,
        max_single,
        max_total,
        &mut total_bytes,
        &mut results,
    );
    results.sort_by(|a, b| a.0.cmp(&b.0));
    results
}

#[allow(clippy::too_many_arguments)]
fn collect_walk(
    root: &Path,
    dir: &Path,
    skip_top_dir: Option<&Path>,
    max_files: usize,
    max_single: u64,
    max_total: u64,
    total_bytes: &mut u64,
    results: &mut Vec<(String, Vec<u8>)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if results.len() >= max_files {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            warn!(path = %path.display(), "ignoring symlink in agy output dir");
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        if let Some(skip) = skip_top_dir
            && rel == skip
        {
            continue;
        }
        if meta.is_dir() {
            collect_walk(
                root,
                &path,
                None,
                max_files,
                max_single,
                max_total,
                total_bytes,
                results,
            );
        } else if meta.is_file() {
            let size = meta.len();
            if size > max_single || total_bytes.saturating_add(size) > max_total {
                warn!(path = %path.display(), size, "skipping oversized agy output file");
                continue;
            }
            if let Ok(bytes) = std::fs::read(&path) {
                *total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                results.push((rel.to_string_lossy().into_owned(), bytes));
            }
        }
    }
}

fn dir_size_no_symlinks(root: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut sum = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            sum = sum.saturating_add(dir_size_no_symlinks(&path));
        } else if meta.is_file() {
            sum = sum.saturating_add(meta.len());
        }
    }
    sum
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_agy_json_handles_clean_and_prefixed_stdout() {
        let raw = r#"{"conversation_id":"abc-123","status":"SUCCESS","response":"Done!","num_turns":2,"usage":{"input_tokens":100,"output_tokens":50,"total_tokens":150}}"#;
        let parsed = parse_agy_json(raw).unwrap();
        assert_eq!(parsed.conversation_id, "abc-123");
        assert_eq!(parsed.status, "SUCCESS");
        assert_eq!(parsed.response, "Done!");
        assert_eq!(parsed.num_turns, 2);
        assert_eq!(parsed.usage.unwrap().total_tokens, 150);

        let noisy = format!("notice: loading skill\n{raw}\n");
        let parsed2 = parse_agy_json(&noisy).unwrap();
        assert_eq!(parsed2.conversation_id, "abc-123");
    }

    #[test]
    fn collect_files_skips_symlinks_and_page_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("out");
        let page = out.join("page");
        std::fs::create_dir_all(&page).unwrap();
        std::fs::write(out.join("chart.png"), b"png-bytes").unwrap();
        std::fs::write(page.join("index.html"), b"<h1>hi</h1>").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", out.join("escape.txt")).unwrap();

        let non_page = collect_files_no_symlinks(&out, Some(Path::new("page")), 4, 1024, 2048);
        assert_eq!(non_page.len(), 1);
        assert_eq!(non_page[0].0, "chart.png");

        let page_files = collect_files_no_symlinks(&page, None, 10, 1024, 2048);
        assert_eq!(page_files.len(), 1);
        assert_eq!(page_files[0].0, "index.html");
    }

    #[test]
    fn constant_time_eq_checks_content_and_length() {
        assert!(constant_time_eq(
            b"super-secret-token",
            b"super-secret-token"
        ));
        assert!(!constant_time_eq(
            b"super-secret-token",
            b"super-secret-tokeN"
        ));
        assert!(!constant_time_eq(b"super-secret-token", b"short"));
        assert!(!constant_time_eq(b"short", b"short-extra"));
        assert!(!constant_time_eq(b"abc\0", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abc\0"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn validate_model_accepts_safe_slugs_and_rejects_flags_or_shell_chars() {
        for ok in [
            "gemini-4-neon",
            "anthropic/claude-opus-4:latest",
            "gpt_5.1-preview",
        ] {
            assert_eq!(validate_model(ok).unwrap(), ok);
        }
        for bad in [
            "",
            "   ",
            "-dangerous-flag",
            "--sandbox=false",
            "bad model",
            "model;rm -rf /",
            "model\nnewline",
            &"a".repeat(129),
        ] {
            assert!(validate_model(bad).is_err(), "expected {bad:?} rejected");
        }
    }

    #[test]
    fn build_worker_prompt_gates_page_dir_on_expect_page() {
        let ws = Path::new("/ws");
        let inp = Path::new("/job/inputs");
        let out = Path::new("/job/out");
        let page = Path::new("/job/out/page");
        let no_page = build_worker_prompt("do research", ws, inp, out, page, &[], false);
        assert!(!no_page.contains("/job/out/page"));
        let with_page = build_worker_prompt("build app", ws, inp, out, page, &[], true);
        assert!(with_page.contains("/job/out/page"));
    }

    #[tokio::test]
    async fn read_http_headers_bounded_preserves_body_and_blocks_newline_free_flood() {
        // Valid request with body immediately following \r\n\r\n.
        let payload =
            b"POST /run HTTP/1.1\r\nAuthorization: Bearer tok\r\nContent-Length: 4\r\n\r\nBODY";
        let mut reader = BufReader::new(&payload[..]);
        let res = read_http_headers_bounded(&mut reader, 1024, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(
            res,
            HeaderReadOutcome::Lines(vec![
                "POST /run HTTP/1.1".to_string(),
                "Authorization: Bearer tok".to_string(),
                "Content-Length: 4".to_string(),
            ])
        );
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"BODY");

        // Unauthenticated flood without any newline must stop at max_bytes instead of OOMing.
        let flood = vec![b'A'; 4096];
        let mut flood_reader = BufReader::new(&flood[..]);
        let res = read_http_headers_bounded(&mut flood_reader, 512, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(res, HeaderReadOutcome::TooLarge);
    }

    #[tokio::test]
    async fn execute_run_rejects_excessive_input_count_and_reaps_detached_children() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_agy = tmp.path().join("fake-agy.sh");
        // Script spawns a detached `sleep 30` inheriting stdout/stderr, prints valid JSON, and exits 0.
        std::fs::write(
            &fake_agy,
            "#!/bin/sh\nsleep 30 &\necho '{\"status\":\"SUCCESS\",\"response\":\"done\",\"conversation_id\":\"c1\",\"num_turns\":1}'\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let state = Arc::new(DaemonState {
            cfg: DaemonConfig {
                socket_path: None,
                http_bind: None,
                http_token: None,
                agy_bin: fake_agy,
                state_dir: tmp.path().to_path_buf(),
                max_concurrent: 1,
                default_model: None,
                default_effort: None,
                sandbox: false,
            },
            sem: Arc::new(Semaphore::new(1)),
            http_conns: Arc::new(Semaphore::new(4)),
            active_jobs: AtomicUsize::new(0),
            next_job_id: AtomicU64::new(1),
            health_cache: Mutex::new(None),
        });
        std::fs::create_dir_all(state.cfg.workspace_dir()).unwrap();
        std::fs::create_dir_all(state.cfg.jobs_dir()).unwrap();

        // 1. Over-limit input count is rejected immediately before semaphore/disk staging.
        let too_many = AgyRunRequest {
            prompt: "hi".into(),
            model: None,
            effort: None,
            resume_conversation_id: None,
            timeout_secs: 60,
            inputs: (0..=MAX_INPUT_FILES)
                .map(|i| FileMeta {
                    path: format!("f{i}.txt"),
                    size: 0,
                })
                .collect(),
            expect_page: false,
            request_id: None,
        };
        let mut empty_stream: &[u8] = &[];
        let err = execute_run(&state, &mut empty_stream, too_many)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("too many staged inputs"));

        // 2. Detached child holding stdout/stderr must NOT hang `execute_run` forever;
        //    bounded pipe drain + `pg_guard.kill_now()` must complete promptly and release `sem`.
        let req = AgyRunRequest {
            prompt: "hi".into(),
            model: None,
            effort: None,
            resume_conversation_id: None,
            timeout_secs: 60,
            inputs: Vec::new(),
            expect_page: false,
            request_id: None,
        };
        let started = Instant::now();
        let mut empty_stream2: &[u8] = &[];
        let (resp, _, _) = execute_run(&state, &mut empty_stream2, req).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "detached child hung execute_run for {:?}",
            started.elapsed()
        );
        assert_eq!(resp.status, "SUCCESS");
        assert_eq!(
            state.sem.available_permits(),
            1,
            "semaphore permit must be released after job"
        );
    }

    #[test]
    fn sanitize_request_id_strips_header_injection_and_caps_length() {
        assert_eq!(
            sanitize_request_id("  req_123-abc  "),
            Some("req_123-abc".to_string())
        );
        assert_eq!(
            sanitize_request_id("ok\r\nX-Evil: 1"),
            Some("okX-Evil1".to_string())
        );
        assert_eq!(sanitize_request_id(" \r\n:; "), None);
        let long = "a".repeat(80);
        assert_eq!(sanitize_request_id(&long), Some("a".repeat(64)));
    }
}
