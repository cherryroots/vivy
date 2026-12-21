//! `vivy-sandboxd`: dedicated hardened sandbox runner daemon for Vivy.
//!
//! Runs as its own OS user/service (the ONLY service with Docker/gVisor access) and listens
//! on a restricted Unix domain socket (`/run/vivy-sandbox/sandbox.sock`, mode `0660`).
//!
//! Security layers:
//! - gVisor (`runsc`) user-space kernel intercepts every container syscall.
//! - Non-root container user (`65532:65532`), `--read-only` rootfs, `--cap-drop=ALL`,
//!   `--security-opt=no-new-privileges:true`, strict CPU/RAM/PID/timeout/tmpfs limits.
//! - Offline (`--network=none`) by default; opt-in `network: true` attaches only to a
//!   Docker `--internal` bridge (no default route) with a per-job authenticated
//!   SSRF-blocking HTTP/HTTPS proxy bound exclusively to the internal bridge IP.
//! - Symlink-free host file reads on `/work/out` and `/workspace` (blocks symlink escapes).

#[path = "../util/sandbox_proto.rs"]
mod proto;
#[path = "../util/telemetry.rs"]
mod telemetry;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use serde::Deserialize;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{Instrument as _, info, info_span, warn};

use proto::{
    DEFAULT_SOCKET_PATH, DEFAULT_WORKSPACE_QUOTA_BYTES, DaemonRequest, DaemonResponse, HealthInfo,
    Language, MAX_INPUT_FILE_BYTES, MAX_OUTPUT_FILE_BYTES, MAX_PAGE_BYTES, MAX_PAGE_FILES,
    MAX_STREAM_CAPTURE_BYTES, MAX_TIMEOUT_SECS, MAX_TOTAL_INPUT_BYTES, MAX_TOTAL_OUTPUT_BYTES,
    OutputFileMeta, RunRequest, RunResponse, TtsJob, WorkspaceAction, WorkspaceEntry,
    WorkspaceRequest, WorkspaceResponse, is_public_ip, read_frame, sanitize_rel_path,
    validate_proxy_host, validate_workspace_id, write_frame,
};

const FALLBACK_CONTAINER_UID_GID: &str = "65532:65532";
const MAX_WALK_DEPTH: usize = 32;
const MAX_REGULAR_LIST_ENTRIES: usize = 1000;
const MAX_PROXY_HEADER_BYTES: usize = 16 * 1024;
const MAX_PROXY_CONNECTIONS_GLOBAL: usize = 128;
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PROXY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const FRAME_READ_TIMEOUT: Duration = Duration::from_secs(30);
const INPUT_STREAM_TIMEOUT: Duration = Duration::from_secs(120);
const DOCKER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
const DOCKER_CHILD_REAP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RECORDED_HOSTS: usize = 50;
const MAX_WORKSPACE_LIST_ENTRIES: usize = 500;
const DEFAULT_WORKSPACE_READ_BYTES: usize = 64 * 1024;
const MAX_WORKSPACE_READ_BYTES: usize = 256 * 1024;
const DEFAULT_WARM_KOKORO: bool = true;
const DEFAULT_WARM_POOL_SIZE: usize = 1;
const MAX_WARM_POOL_SIZE: usize = 4;
const DEFAULT_WARM_IDLE_SECS: u64 = 900;
const MIN_WARM_IDLE_SECS: u64 = 60;
const MAX_WARM_IDLE_SECS: u64 = 86_400;
const WARM_REAP_INTERVAL: Duration = Duration::from_secs(30);
const WARM_KOKORO_BOOT_TIMEOUT: Duration = Duration::from_secs(45);
const WARM_CONTAINER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileSandboxSection {
    warm_kokoro: Option<bool>,
    warm_pool_size: Option<usize>,
    warm_idle_secs: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FileConfigRoot {
    sandbox: FileSandboxSection,
}

fn parse_bool_env(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn read_sandbox_section_best_effort() -> FileSandboxSection {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("VIVY_CONFIG") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    candidates.push(PathBuf::from("/etc/vivy/config.toml"));
    candidates.push(PathBuf::from("config.toml"));

    for path in candidates {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(parsed) = toml::from_str::<FileConfigRoot>(&text) {
            return parsed.sandbox;
        }
    }
    FileSandboxSection::default()
}

#[derive(Debug, Clone)]
struct DaemonConfig {
    socket_path: PathBuf,
    state_dir: PathBuf,
    image: String,
    runtime: String,
    internal_network: String,
    proxy_bind: Option<SocketAddr>,
    proxy_url_host: Option<String>,
    max_concurrent: usize,
    max_per_user: usize,
    cpus: String,
    memory: String,
    pids_limit: usize,
    workspace_quota_bytes: u64,
    proxy_max_conns: usize,
    proxy_max_bytes: u64,
    warm_kokoro: bool,
    warm_pool_size: usize,
    warm_idle_secs: u64,
}

impl DaemonConfig {
    fn from_env() -> Result<Self> {
        let file_sandbox = read_sandbox_section_best_effort();
        Self::from_env_with_sandbox_section(&file_sandbox)
    }

    fn from_env_with_sandbox_section(file_sandbox: &FileSandboxSection) -> Result<Self> {
        let env_str = |k: &str, default: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.to_string())
        };
        let env_usize = |k: &str, default: usize| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        };
        let env_u64 = |k: &str, default: u64| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        };

        let proxy_bind_raw = env_str("VIVY_SANDBOX_PROXY_BIND", "172.30.0.1:3128");
        let (proxy_bind, proxy_url_host) = if proxy_bind_raw.eq_ignore_ascii_case("off")
            || proxy_bind_raw.eq_ignore_ascii_case("none")
        {
            (None, None)
        } else {
            let addr: SocketAddr = proxy_bind_raw.parse().with_context(|| {
                format!("parsing VIVY_SANDBOX_PROXY_BIND='{proxy_bind_raw}' as ip:port")
            })?;
            let host = env_str("VIVY_SANDBOX_PROXY_URL_HOST", &addr.to_string());
            (Some(addr), Some(host))
        };

        let warm_kokoro = std::env::var("VIVY_SANDBOX_WARM_KOKORO")
            .ok()
            .and_then(|v| parse_bool_env(&v))
            .unwrap_or_else(|| file_sandbox.warm_kokoro.unwrap_or(DEFAULT_WARM_KOKORO));
        let warm_pool_size = env_usize(
            "VIVY_SANDBOX_WARM_POOL_SIZE",
            file_sandbox
                .warm_pool_size
                .unwrap_or(DEFAULT_WARM_POOL_SIZE),
        )
        .min(MAX_WARM_POOL_SIZE);
        let warm_idle_secs = env_u64(
            "VIVY_SANDBOX_WARM_IDLE_SECS",
            file_sandbox
                .warm_idle_secs
                .unwrap_or(DEFAULT_WARM_IDLE_SECS),
        )
        .clamp(MIN_WARM_IDLE_SECS, MAX_WARM_IDLE_SECS);

        Ok(Self {
            socket_path: PathBuf::from(env_str("VIVY_SANDBOX_SOCKET", DEFAULT_SOCKET_PATH)),
            state_dir: PathBuf::from(env_str("VIVY_SANDBOX_STATE_DIR", "/var/lib/vivy-sandbox")),
            image: env_str("VIVY_SANDBOX_IMAGE", "vivy-sandbox:latest"),
            runtime: env_str("VIVY_SANDBOX_RUNTIME", "runsc"),
            internal_network: env_str("VIVY_SANDBOX_NETWORK", "vivy-sandbox-internal"),
            proxy_bind,
            proxy_url_host,
            max_concurrent: env_usize("VIVY_SANDBOX_MAX_CONCURRENT", 2).clamp(1, 16),
            max_per_user: env_usize("VIVY_SANDBOX_MAX_PER_USER", 1).clamp(1, 4),
            cpus: env_str("VIVY_SANDBOX_CPUS", "2"),
            memory: env_str("VIVY_SANDBOX_MEMORY", "2g"),
            pids_limit: env_usize("VIVY_SANDBOX_PIDS", 256).clamp(32, 1024),
            workspace_quota_bytes: env_u64(
                "VIVY_SANDBOX_WORKSPACE_QUOTA_BYTES",
                DEFAULT_WORKSPACE_QUOTA_BYTES,
            ),
            proxy_max_conns: env_usize("VIVY_SANDBOX_PROXY_MAX_CONNS", 60).clamp(5, 500),
            proxy_max_bytes: env_u64("VIVY_SANDBOX_PROXY_MAX_BYTES", 100 * 1024 * 1024),
            warm_kokoro,
            warm_pool_size,
            warm_idle_secs,
        })
    }

    fn runs_dir(&self) -> PathBuf {
        self.state_dir.join("runs")
    }

    fn workspaces_dir(&self) -> PathBuf {
        self.state_dir.join("workspaces")
    }
}

struct ProxyJobState {
    max_conns: usize,
    max_bytes: u64,
    conns: AtomicUsize,
    bytes: AtomicU64,
    blocked: AtomicUsize,
    hosts: Mutex<HashSet<String>>,
}

impl ProxyJobState {
    fn new(max_conns: usize, max_bytes: u64) -> Self {
        Self {
            max_conns,
            max_bytes,
            conns: AtomicUsize::new(0),
            bytes: AtomicU64::new(0),
            blocked: AtomicUsize::new(0),
            hosts: Mutex::new(HashSet::new()),
        }
    }

    fn try_take_conn(&self) -> bool {
        let prev = self.conns.fetch_add(1, Ordering::Relaxed);
        if prev >= self.max_conns {
            self.conns.fetch_sub(1, Ordering::Relaxed);
            false
        } else {
            true
        }
    }

    fn record_host(&self, host: &str) {
        let mut guard = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < MAX_RECORDED_HOSTS {
            guard.insert(host.to_ascii_lowercase());
        }
    }

    fn add_bytes(&self, n: u64) -> bool {
        let total = self.bytes.fetch_add(n, Ordering::Relaxed).saturating_add(n);
        total <= self.max_bytes
    }

    fn summary(&self) -> (Vec<String>, usize, u64) {
        let mut hosts: Vec<String> = self
            .hosts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        hosts.sort();
        (
            hosts,
            self.blocked.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }
}

const TRUSTED_KOKORO_LOOP: &str = r#"
import json
import os
import shutil
import sys
import vivy_tts

proto_out = os.fdopen(os.dup(1), "w", buffering=1, encoding="utf-8")
os.dup2(2, 1)

def _wipe_dir(p):
    if not os.path.isdir(p):
        return
    for entry in os.scandir(p):
        if entry.is_dir(follow_symlinks=False):
            shutil.rmtree(entry.path)
        else:
            os.unlink(entry.path)

vivy_tts.get_engine()
proto_out.write(json.dumps({"ready": True}) + "\n")
proto_out.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
        _wipe_dir("/work/out")
        _wipe_dir("/work/inputs")
        _wipe_dir("/tmp")
        _wipe_dir("/dev/shm")
        out_rel = os.path.normpath(str(req["output"])).lstrip("/")
        if not out_rel or out_rel.startswith("..") or "\\" in out_rel:
            raise ValueError("invalid output path")
        out_path = os.path.join("/work/out", out_rel)
        os.makedirs(os.path.dirname(out_path), exist_ok=True)
        info = vivy_tts.speak(str(req["text"]), out_path, voice=str(req.get("voice") or "af_heart"))
        _wipe_dir("/tmp")
        _wipe_dir("/dev/shm")
        proto_out.write(json.dumps({"ok": True, "info": info}) + "\n")
        proto_out.flush()
    except Exception as exc:
        try:
            _wipe_dir("/tmp")
            _wipe_dir("/dev/shm")
        except Exception:
            pass
        proto_out.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
        proto_out.flush()
        sys.exit(1)
"#;

struct WarmKokoroWorker {
    container_name: String,
    work_dir: PathBuf,
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    stderr_task: tokio::task::JoinHandle<(Vec<u8>, bool)>,
    last_used: Instant,
}

#[derive(Debug)]
struct WarmPoolSlot {
    container_name: String,
    work_dir: PathBuf,
    last_used: Instant,
}

#[derive(Default)]
struct WarmPoolState {
    idle: Vec<WarmPoolSlot>,
    active_count: usize,
}

enum WarmSlotLease {
    Existing(WarmPoolSlot),
    New,
}

struct WarmPoolActiveGuard {
    state: Arc<DaemonState>,
    released: bool,
}

impl WarmPoolActiveGuard {
    async fn release(mut self) {
        self.released = true;
        let mut pool = self.state.warm_pool.lock().await;
        pool.active_count = pool.active_count.saturating_sub(1);
    }
}

impl Drop for WarmPoolActiveGuard {
    fn drop(&mut self) {
        if !self.released {
            let state = Arc::clone(&self.state);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let mut pool = state.warm_pool.lock().await;
                    pool.active_count = pool.active_count.saturating_sub(1);
                });
            }
        }
    }
}

struct DaemonState {
    config: DaemonConfig,
    global_slots: Arc<Semaphore>,
    proxy_conns: Arc<Semaphore>,
    active_jobs: AtomicUsize,
    per_user: Mutex<HashMap<String, usize>>,
    proxy_tokens: Mutex<HashMap<String, Arc<ProxyJobState>>>,
    workspace_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    workspace_usage: Mutex<HashMap<String, u64>>,
    warm_kokoro: tokio::sync::Mutex<Option<WarmKokoroWorker>>,
    warm_pool: tokio::sync::Mutex<WarmPoolState>,
}

impl DaemonState {
    fn new(config: DaemonConfig) -> Self {
        Self {
            global_slots: Arc::new(Semaphore::new(config.max_concurrent)),
            proxy_conns: Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS_GLOBAL)),
            active_jobs: AtomicUsize::new(0),
            per_user: Mutex::new(HashMap::new()),
            proxy_tokens: Mutex::new(HashMap::new()),
            workspace_locks: Mutex::new(HashMap::new()),
            workspace_usage: Mutex::new(HashMap::new()),
            warm_kokoro: tokio::sync::Mutex::new(None),
            warm_pool: tokio::sync::Mutex::new(WarmPoolState::default()),
            config,
        }
    }

    fn workspace_lock(&self, ws_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self
            .workspace_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(ws_id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn cached_workspace_usage(&self, ws_id: &str) -> Option<u64> {
        self.workspace_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(ws_id)
            .copied()
    }

    fn set_workspace_usage(&self, ws_id: &str, used: u64) {
        self.workspace_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ws_id.to_string(), used);
    }

    fn invalidate_workspace_usage(&self, ws_id: &str) {
        self.workspace_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(ws_id);
    }

    async fn get_or_measure_workspace_usage(&self, ws_id: &str, ws_root: &Path) -> Result<u64> {
        if let Some(used) = self.cached_workspace_usage(ws_id) {
            return Ok(used);
        }
        let ws_for_size = ws_root.to_path_buf();
        let used = tokio::task::spawn_blocking(move || dir_size_no_symlinks(&ws_for_size))
            .await
            .context("workspace usage task failed")??;
        self.set_workspace_usage(ws_id, used);
        Ok(used)
    }

    fn acquire_user_slot(self: &Arc<Self>, user_id: &str) -> Result<UserSlotGuard> {
        let mut map = self.per_user.lock().unwrap_or_else(|e| e.into_inner());
        let count = map.entry(user_id.to_string()).or_insert(0);
        if *count >= self.config.max_per_user {
            bail!(
                "you already have {} sandbox job running; wait for it to finish",
                self.config.max_per_user
            );
        }
        *count += 1;
        Ok(UserSlotGuard {
            state: Arc::clone(self),
            user_id: user_id.to_string(),
        })
    }

    fn register_proxy_token(
        self: &Arc<Self>,
    ) -> Result<(String, Arc<ProxyJobState>, ProxyTokenGuard)> {
        let token = random_hex::<16>()?;
        let job = Arc::new(ProxyJobState::new(
            self.config.proxy_max_conns,
            self.config.proxy_max_bytes,
        ));
        self.proxy_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(token.clone(), Arc::clone(&job));
        let guard = ProxyTokenGuard {
            state: Arc::clone(self),
            token: token.clone(),
        };
        Ok((token, job, guard))
    }

    fn lookup_proxy_token(&self, provided: &str) -> Option<Arc<ProxyJobState>> {
        let map = self.proxy_tokens.lock().unwrap_or_else(|e| e.into_inner());
        let mut matched = None;
        for (expected, job) in map.iter() {
            if constant_time_eq(expected.as_bytes(), provided.as_bytes()) {
                matched = Some(Arc::clone(job));
            }
        }
        matched
    }
}

fn random_hex<const N: usize>() -> Result<String> {
    use std::fmt::Write as _;
    use std::io::Read as _;
    let mut buf = [0u8; N];
    let mut f = std::fs::File::open("/dev/urandom")
        .context("opening /dev/urandom for cryptographic randomness")?;
    f.read_exact(&mut buf)
        .context("reading random bytes from /dev/urandom")?;
    let mut out = String::with_capacity(N * 2);
    for b in buf {
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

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

struct UserSlotGuard {
    state: Arc<DaemonState>,
    user_id: String,
}

impl Drop for UserSlotGuard {
    fn drop(&mut self) {
        let mut map = self
            .state
            .per_user
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.user_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.user_id);
            }
        }
    }
}

struct ProxyTokenGuard {
    state: Arc<DaemonState>,
    token: String,
}

impl Drop for ProxyTokenGuard {
    fn drop(&mut self) {
        self.state
            .proxy_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.token);
    }
}

struct ActiveJobGuard {
    state: Arc<DaemonState>,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        self.state.active_jobs.fetch_sub(1, Ordering::Relaxed);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _sentry_guard = telemetry::init_sentry("vivy-sandboxd");
    telemetry::init_daemon_tracing();

    let config = DaemonConfig::from_env()?;
    tokio::fs::create_dir_all(config.runs_dir())
        .await
        .context("creating runs directory")?;
    tokio::fs::create_dir_all(config.workspaces_dir())
        .await
        .context("creating workspaces directory")?;

    sweep_orphans(&config).await;
    if config.proxy_bind.is_some() {
        verify_internal_network(&config).await;
    }

    let state = Arc::new(DaemonState::new(config.clone()));

    // Periodically reap idle warm Kokoro / warm pool containers after `warm_idle_secs`.
    let reaper_state = Arc::clone(&state);
    let reaper_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(WARM_REAP_INTERVAL);
        interval.tick().await;
        loop {
            interval.tick().await;
            reap_idle_warm_containers(&reaper_state).await;
        }
    });

    if let Some(proxy_addr) = config.proxy_bind {
        let proxy_listener = TcpListener::bind(proxy_addr)
            .await
            .with_context(|| format!("binding SSRF proxy on {proxy_addr}"))?;
        info!(%proxy_addr, "SSRF-blocking HTTP/HTTPS proxy listening");
        let proxy_state = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                match proxy_listener.accept().await {
                    Ok((stream, peer)) => {
                        let Ok(conn_permit) = proxy_state.proxy_conns.clone().try_acquire_owned()
                        else {
                            warn!(%peer, "proxy global connection limit reached; dropping client");
                            drop(stream);
                            continue;
                        };
                        let st = Arc::clone(&proxy_state);
                        tokio::spawn(async move {
                            let _permit = conn_permit;
                            if let Err(err) = handle_proxy_conn(st, stream, peer).await {
                                warn!(%peer, "proxy connection error: {err:#}");
                            }
                        });
                    }
                    Err(err) => {
                        warn!("proxy accept failed: {err:#}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });
    }

    if let Some(parent) = config.socket_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating socket parent {}", parent.display()))?;
    }
    if config.socket_path.exists() {
        let _ = tokio::fs::remove_file(&config.socket_path).await;
    }

    let listener = UnixListener::bind(&config.socket_path)
        .with_context(|| format!("binding Unix socket at {}", config.socket_path.display()))?;
    std::fs::set_permissions(&config.socket_path, std::fs::Permissions::from_mode(0o660))
        .with_context(|| format!("chmod 0660 {}", config.socket_path.display()))?;

    info!(
        socket = %config.socket_path.display(),
        runtime = %config.runtime,
        image = %config.image,
        max_concurrent = config.max_concurrent,
        "vivy-sandboxd ready"
    );

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            if let Err(err) = handle_client(st, stream).await {
                                warn!("client session error: {err:#}");
                            }
                        });
                    }
                    Err(err) => {
                        warn!("unix socket accept failed: {err:#}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                info!("SIGINT received, shutting down vivy-sandboxd");
                break;
            }
            _ = async {
                if let Some(sig) = sigterm.as_mut() {
                    sig.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                info!("SIGTERM received, shutting down vivy-sandboxd");
                break;
            }
        }
    }

    reaper_handle.abort();
    shutdown_warm_containers(&state).await;
    let _ = tokio::fs::remove_file(&config.socket_path).await;
    Ok(())
}

/// Cleans up any containers or ephemeral run dirs left behind by a previous daemon crash.
async fn sweep_orphans(config: &DaemonConfig) {
    let mut ps_cmd = Command::new("docker");
    ps_cmd
        .env("DOCKER_CONFIG", "/tmp")
        .args(["ps", "-aq", "--filter", "name=^vivy-sbx-"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Ok(Ok(out)) = tokio::time::timeout(DOCKER_CLEANUP_TIMEOUT, ps_cmd.output()).await {
        let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        if !ids.is_empty() {
            warn!(count = ids.len(), "removing orphaned sandbox containers");
            let mut rm_cmd = Command::new("docker");
            rm_cmd
                .env("DOCKER_CONFIG", "/tmp")
                .arg("rm")
                .arg("-f")
                .args(&ids)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let _ = tokio::time::timeout(DOCKER_CLEANUP_TIMEOUT, rm_cmd.status()).await;
        }
    }
    if let Ok(mut rd) = tokio::fs::read_dir(config.runs_dir()).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

/// Checks at startup that the configured Docker internal network is actually `--internal`
/// and disables inter-container communication (`enable_icc=false`), warning loudly otherwise.
async fn verify_internal_network(config: &DaemonConfig) {
    let mut cmd = Command::new("docker");
    cmd.env("DOCKER_CONFIG", "/tmp")
        .args(["network", "inspect", &config.internal_network])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await else {
        warn!(
            network = %config.internal_network,
            "could not inspect Docker internal network at startup"
        );
        return;
    };
    if !out.status.success() {
        warn!(
            network = %config.internal_network,
            "Docker internal network not found; network-enabled sandbox jobs will fail until it is created"
        );
        return;
    }
    if let Ok(arr) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
        && let Some(net) = arr.as_array().and_then(|a| a.first())
    {
        let is_internal = net
            .get("Internal")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let icc = net
            .get("Options")
            .and_then(|o| o.get("com.docker.network.bridge.enable_icc"))
            .and_then(|v| v.as_str())
            .unwrap_or("true");
        if !is_internal {
            warn!(
                network = %config.internal_network,
                "SECURITY WARNING: Docker sandbox network is NOT marked Internal=true; containers could bypass HTTP_PROXY!"
            );
        }
        if icc != "false" {
            warn!(
                network = %config.internal_network,
                enable_icc = icc,
                "SECURITY WARNING: Docker sandbox network does not disable inter-container communication (enable_icc=false)"
            );
        }
    }
}

async fn handle_client(state: Arc<DaemonState>, mut stream: UnixStream) -> Result<()> {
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
            let info = HealthInfo {
                version: env!("CARGO_PKG_VERSION").to_string(),
                runtime: state.config.runtime.clone(),
                image: state.config.image.clone(),
                active_jobs: state.active_jobs.load(Ordering::Relaxed),
                max_concurrent: state.config.max_concurrent,
                proxy_enabled: state.config.proxy_bind.is_some(),
            };
            write_frame(&mut stream, &DaemonResponse::Health(info)).await?;
            stream.flush().await?;
        }
        DaemonRequest::Workspace(wreq) => {
            if let Err(err) = handle_workspace(&state, wreq, &mut stream).await {
                let _ = write_frame(
                    &mut stream,
                    &DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                )
                .await;
                let _ = stream.flush().await;
            }
        }
        DaemonRequest::Run(rreq) => {
            if let Err(err) = handle_run(state, rreq, &mut stream).await {
                let _ = write_frame(
                    &mut stream,
                    &DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                )
                .await;
                let _ = stream.flush().await;
            }
        }
        DaemonRequest::RunTts(treq) => {
            if let Err(err) = handle_run_tts(state, treq, &mut stream).await {
                let _ = write_frame(
                    &mut stream,
                    &DaemonResponse::Error {
                        message: format!("{err:#}"),
                    },
                )
                .await;
                let _ = stream.flush().await;
            }
        }
    }
    Ok(())
}

async fn handle_workspace(
    state: &DaemonState,
    req: WorkspaceRequest,
    stream: &mut UnixStream,
) -> Result<()> {
    validate_workspace_id(&req.workspace_id)?;
    let req_id = req
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("-")
        .to_string();
    let span = info_span!("sandbox_workspace", %req_id, workspace_id = %req.workspace_id);
    handle_workspace_inner(state, req, stream)
        .instrument(span)
        .await
}

async fn handle_workspace_inner(
    state: &DaemonState,
    req: WorkspaceRequest,
    stream: &mut UnixStream,
) -> Result<()> {
    let _ws_guard = tokio::time::timeout(
        Duration::from_secs(15),
        state.workspace_lock(&req.workspace_id).lock_owned(),
    )
    .await
    .context("workspace is currently busy with an active sandbox job; try again shortly")?;

    let ws_root = state.config.workspaces_dir().join(&req.workspace_id);
    ensure_dir_accessible(&ws_root).await?;
    let quota = state.config.workspace_quota_bytes;

    let (resp, payload): (WorkspaceResponse, Option<Vec<u8>>) = match req.action {
        WorkspaceAction::Stat { path } => {
            let rel = sanitize_rel_path(&path)?;
            let ws_stat = ws_root.clone();
            let rel_stat = rel.clone();
            let entry = tokio::task::spawn_blocking(move || -> Result<Option<WorkspaceEntry>> {
                let target = resolve_no_symlinks(&ws_stat, &rel_stat)?;
                let entry = match std::fs::symlink_metadata(&target) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            anyhow::bail!("symlinks are not permitted in /workspace");
                        }
                        let modified_at = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        Some(WorkspaceEntry {
                            path: rel_stat.to_string_lossy().replace('\\', "/"),
                            is_dir: meta.is_dir(),
                            size: if meta.is_dir() { 0 } else { meta.len() },
                            modified_at,
                        })
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e.into()),
                };
                Ok(entry)
            })
            .await
            .context("workspace stat task failed")??;
            let used = state
                .get_or_measure_workspace_usage(&req.workspace_id, &ws_root)
                .await?;
            (
                WorkspaceResponse {
                    used_bytes: used,
                    quota_bytes: quota,
                    entries: entry.into_iter().collect(),
                    content: None,
                    truncated: false,
                    deleted: false,
                    byte_size: 0,
                },
                None,
            )
        }
        WorkspaceAction::Usage => {
            let used = state
                .get_or_measure_workspace_usage(&req.workspace_id, &ws_root)
                .await?;
            (
                WorkspaceResponse {
                    used_bytes: used,
                    quota_bytes: quota,
                    entries: Vec::new(),
                    content: None,
                    truncated: false,
                    deleted: false,
                    byte_size: 0,
                },
                None,
            )
        }
        WorkspaceAction::List { path } => {
            let ws_for_list = ws_root.clone();
            let is_root_list = path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none();
            let (entries, truncated, walked_bytes, capped) =
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let target = match path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(rel) => resolve_no_symlinks(&ws_for_list, &sanitize_rel_path(rel)?)?,
                        None => ws_for_list.clone(),
                    };
                    let mut entries = Vec::new();
                    let (walked_bytes, capped) =
                        collect_workspace_entries_with_size(&ws_for_list, &target, &mut entries)?;
                    let truncated = entries.len() > MAX_WORKSPACE_LIST_ENTRIES;
                    entries.truncate(MAX_WORKSPACE_LIST_ENTRIES);
                    entries.sort_by(|a, b| a.path.cmp(&b.path));
                    Ok((entries, truncated, walked_bytes, capped))
                })
                .await
                .context("workspace list task failed")??;
            let used = if is_root_list && !capped {
                state.set_workspace_usage(&req.workspace_id, walked_bytes);
                walked_bytes
            } else {
                state
                    .get_or_measure_workspace_usage(&req.workspace_id, &ws_root)
                    .await?
            };
            (
                WorkspaceResponse {
                    used_bytes: used,
                    quota_bytes: quota,
                    entries,
                    content: None,
                    truncated,
                    deleted: false,
                    byte_size: 0,
                },
                None,
            )
        }
        WorkspaceAction::Read { path, max_bytes } => {
            let rel = sanitize_rel_path(&path)?;
            let cap = max_bytes
                .unwrap_or(DEFAULT_WORKSPACE_READ_BYTES)
                .clamp(1024, MAX_WORKSPACE_READ_BYTES);
            let ws_open = ws_root.clone();
            let rel_open = rel.clone();
            let (std_file, file_len) =
                tokio::task::spawn_blocking(move || open_file_no_follow_at(&ws_open, &rel_open))
                    .await
                    .context("workspace open task failed")??;
            let file = tokio::fs::File::from_std(std_file);
            // Read up to `cap + 1` bytes directly from the verified fd to detect truncation
            // without trusting a separate stat.
            let mut buf = Vec::with_capacity((cap + 1).min(file_len as usize + 1));
            file.take((cap + 1) as u64).read_to_end(&mut buf).await?;
            let truncated = buf.len() > cap;
            if truncated {
                buf.truncate(cap);
            }
            let content = decode_utf8_with_truncation(buf, truncated).ok_or_else(|| {
                anyhow::anyhow!(
                    "'{}' is a binary file ({file_len} bytes); inspect or process it via sandbox_run",
                    rel.display(),
                )
            })?;
            let used = state
                .get_or_measure_workspace_usage(&req.workspace_id, &ws_root)
                .await?;
            (
                WorkspaceResponse {
                    used_bytes: used,
                    quota_bytes: quota,
                    entries: Vec::new(),
                    content: Some(content),
                    truncated,
                    deleted: false,
                    byte_size: 0,
                },
                None,
            )
        }
        WorkspaceAction::Delete { path } => {
            let rel = sanitize_rel_path(&path)?;
            let ws_del = ws_root.clone();
            let cached_before = state.cached_workspace_usage(&req.workspace_id);
            let del_res = tokio::task::spawn_blocking(move || -> Result<u64> {
                let removed_bytes = if cached_before.is_some() {
                    measure_delete_target_no_symlinks(&ws_del, &rel)
                } else {
                    None
                };
                delete_no_follow_at(&ws_del, &rel)?;
                if let (Some(prev), Some(rem)) = (cached_before, removed_bytes) {
                    Ok(prev.saturating_sub(rem))
                } else {
                    dir_size_no_symlinks(&ws_del)
                }
            })
            .await
            .context("workspace delete task failed")?;
            let used = match del_res {
                Ok(used) => {
                    state.set_workspace_usage(&req.workspace_id, used);
                    used
                }
                Err(err) => {
                    state.invalidate_workspace_usage(&req.workspace_id);
                    return Err(err);
                }
            };
            (
                WorkspaceResponse {
                    used_bytes: used,
                    quota_bytes: quota,
                    entries: Vec::new(),
                    content: None,
                    truncated: false,
                    deleted: true,
                    byte_size: 0,
                },
                None,
            )
        }
        WorkspaceAction::Write { path, size } => {
            let rel = sanitize_rel_path(&path)?;
            if size > MAX_INPUT_FILE_BYTES {
                bail!(
                    "workspace write '{}' too large ({size} bytes, max {MAX_INPUT_FILE_BYTES})",
                    rel.display()
                );
            }
            let used_before = state
                .get_or_measure_workspace_usage(&req.workspace_id, &ws_root)
                .await?;
            let ws_old = ws_root.clone();
            let rel_old = rel.clone();
            let old_size = tokio::task::spawn_blocking(move || {
                existing_regular_file_size_no_follow(&ws_old, &rel_old)
            })
            .await
            .context("workspace existing file size check failed")?;
            let projected_used =
                (i128::from(used_before) + i128::from(size) - i128::from(old_size)).max(0) as u64;
            if projected_used > quota {
                bail!(
                    "workspace quota exceeded ({used_before} - {old_size} + {size} > {quota} bytes); clean up /workspace first"
                );
            }
            let ws_create = ws_root.clone();
            let rel_create = rel.clone();
            let std_file = tokio::task::spawn_blocking(move || {
                create_file_no_follow_at(&ws_create, &rel_create)
            })
            .await
            .context("workspace create task failed")??;
            let mut file = tokio::fs::File::from_std(std_file);
            let mut limited = stream.take(size);
            let stream_res = async {
                let copied = tokio::time::timeout(
                    INPUT_STREAM_TIMEOUT,
                    tokio::io::copy(&mut limited, &mut file),
                )
                .await
                .context("timed out reading workspace file payload")?
                .with_context(|| format!("streaming payload for '{}'", rel.display()))?;
                if copied != size {
                    bail!(
                        "unexpected EOF while streaming workspace file '{}' ({copied}/{size} bytes)",
                        rel.display()
                    );
                }
                file.flush().await?;
                Ok::<(), anyhow::Error>(())
            }
            .await;
            drop(file);
            if let Err(err) = stream_res {
                state.invalidate_workspace_usage(&req.workspace_id);
                return Err(err);
            }
            state.set_workspace_usage(&req.workspace_id, projected_used);
            (
                WorkspaceResponse {
                    used_bytes: projected_used,
                    quota_bytes: quota,
                    entries: Vec::new(),
                    content: None,
                    truncated: false,
                    deleted: false,
                    byte_size: size,
                },
                None,
            )
        }
        WorkspaceAction::ReadBytes { path, max_bytes } => {
            let rel = sanitize_rel_path(&path)?;
            let cap = max_bytes
                .unwrap_or(MAX_OUTPUT_FILE_BYTES)
                .min(MAX_OUTPUT_FILE_BYTES);
            let ws_open = ws_root.clone();
            let rel_open = rel.clone();
            let (std_file, file_len) =
                tokio::task::spawn_blocking(move || open_file_no_follow_at(&ws_open, &rel_open))
                    .await
                    .context("workspace open task failed")??;
            if file_len > cap {
                bail!(
                    "workspace file '{}' is too large ({file_len} bytes, max {cap})",
                    rel.display()
                );
            }
            let file = tokio::fs::File::from_std(std_file);
            let mut buf = Vec::with_capacity(file_len as usize);
            file.take(cap.saturating_add(1))
                .read_to_end(&mut buf)
                .await?;
            if buf.len() as u64 > cap {
                bail!(
                    "workspace file '{}' exceeded {cap} bytes while reading",
                    rel.display()
                );
            }
            let used = state
                .get_or_measure_workspace_usage(&req.workspace_id, &ws_root)
                .await?;
            let byte_size = buf.len() as u64;
            (
                WorkspaceResponse {
                    used_bytes: used,
                    quota_bytes: quota,
                    entries: Vec::new(),
                    content: None,
                    truncated: false,
                    deleted: false,
                    byte_size,
                },
                Some(buf),
            )
        }
    };

    write_frame(stream, &DaemonResponse::Workspace(resp)).await?;
    if let Some(bytes) = payload {
        stream
            .write_all(&bytes)
            .await
            .context("streaming workspace file bytes")?;
    }
    stream.flush().await?;
    Ok(())
}

fn is_warm_pool_eligible(req: &RunRequest) -> bool {
    !req.network
        && req.workspace_id.is_none()
        && !req.expect_page
        && req.language == Language::Python
}

fn apply_hardened_docker_base(
    cmd: &mut Command,
    config: &DaemonConfig,
    container_name: &str,
    work_dir: &Path,
    detached: bool,
) {
    let container_user = container_uid_gid();
    cmd.env("DOCKER_CONFIG", "/tmp").arg("run");
    if detached {
        cmd.arg("-d");
    } else {
        cmd.arg("--rm").arg("-i");
    }
    cmd.arg("--init")
        .args(["--name", container_name])
        .args(["--runtime", &config.runtime])
        .args(["--user", &container_user])
        .arg("--read-only")
        .args(["--cap-drop", "ALL"])
        .args(["--security-opt", "no-new-privileges:true"])
        .args(["--cpus", &config.cpus])
        .args(["--memory", &config.memory])
        .args(["--memory-swap", &config.memory])
        .args(["--pids-limit", &config.pids_limit.to_string()])
        .args(["--tmpfs", "/tmp:rw,nosuid,nodev,size=256m"])
        .args(["--tmpfs", "/dev/shm:rw,nosuid,nodev,size=256m"])
        .args([
            "--mount",
            &format!("type=bind,src={},dst=/work", work_dir.display()),
        ])
        .args(["--workdir", "/work"]);
}

fn apply_hardened_docker_env(cmd: &mut Command) {
    cmd.args(["-e", "HOME=/tmp"])
        .args(["-e", "TMPDIR=/tmp"])
        .args(["-e", "PYTHONUTF8=1"])
        .args(["-e", "PYTHONIOENCODING=utf-8"])
        .args(["-e", "PYTHONDONTWRITEBYTECODE=1"])
        .args(["-e", "MPLCONFIGDIR=/tmp/matplotlib"])
        .args(["-e", "XDG_CACHE_HOME=/tmp/.cache"])
        .args(["-e", "XDG_CONFIG_HOME=/tmp/.config"])
        .args(["-e", "PLAYWRIGHT_BROWSERS_PATH=/opt/playwright"]);
}

async fn docker_force_remove(container_name: &str) {
    let mut rm_cmd = Command::new("docker");
    rm_cmd
        .env("DOCKER_CONFIG", "/tmp")
        .args(["rm", "-f", container_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if tokio::time::timeout(DOCKER_CLEANUP_TIMEOUT, rm_cmd.status())
        .await
        .is_err()
    {
        warn!(container = %container_name, "timed out running `docker rm -f`");
    }
}

async fn destroy_warm_kokoro(mut worker: WarmKokoroWorker) {
    let _ = worker.child.kill().await;
    let _ = tokio::time::timeout(DOCKER_CHILD_REAP_TIMEOUT, worker.child.wait()).await;
    worker.stderr_task.abort();
    docker_force_remove(&worker.container_name).await;
    let work_dir = worker.work_dir;
    let _ = tokio::task::spawn_blocking(move || {
        make_tree_writable_no_symlinks(&work_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    })
    .await;
}

async fn destroy_warm_pool_slot(slot: WarmPoolSlot) {
    docker_force_remove(&slot.container_name).await;
    let work_dir = slot.work_dir;
    let _ = tokio::task::spawn_blocking(move || {
        make_tree_writable_no_symlinks(&work_dir);
        let _ = std::fs::remove_dir_all(&work_dir);
    })
    .await;
}

fn wipe_host_work_dir_contents(work_dir: &Path) -> Result<()> {
    for sub in ["inputs", "out"] {
        let dir = work_dir.join(sub);
        if dir.exists() {
            make_tree_writable_no_symlinks(&dir);
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let p = entry.path();
                let meta = std::fs::symlink_metadata(&p)?;
                if !meta.file_type().is_symlink() && meta.is_dir() {
                    std::fs::remove_dir_all(&p)?;
                } else {
                    std::fs::remove_file(&p)?;
                }
            }
        }
        std::fs::create_dir_all(&dir)?;
        let _ =
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(dir_mode_for_daemon()));
    }
    for entry in std::fs::read_dir(work_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "inputs" || name == "out" {
            continue;
        }
        let p = entry.path();
        let meta = std::fs::symlink_metadata(&p)?;
        if !meta.file_type().is_symlink() && meta.is_dir() {
            make_tree_writable_no_symlinks(&p);
            std::fs::remove_dir_all(&p)?;
        } else {
            std::fs::remove_file(&p)?;
        }
    }
    Ok(())
}

async fn wipe_warm_slot_between_jobs(slot: &WarmPoolSlot) -> Result<()> {
    let work_dir = slot.work_dir.clone();
    tokio::task::spawn_blocking(move || wipe_host_work_dir_contents(&work_dir))
        .await
        .context("host warm slot cleanup task failed")??;

    let mut exec_cmd = Command::new("docker");
    exec_cmd
        .env("DOCKER_CONFIG", "/tmp")
        .args([
            "exec",
            &slot.container_name,
            "/bin/sh",
            "-c",
            "rm -rf /tmp/* /tmp/.[!.]* /tmp/..?* /dev/shm/* /dev/shm/.[!.]* /dev/shm/..?* && [ -z \"$(ls -A /tmp)\" ] && [ -z \"$(ls -A /dev/shm)\" ]",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(WARM_CONTAINER_CLEANUP_TIMEOUT, exec_cmd.output())
        .await
        .context("timed out wiping warm container /tmp and /dev/shm")?
        .context("running docker exec cleanup on warm container")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("warm container cleanup failed: {}", err.trim());
    }
    Ok(())
}

async fn reap_idle_warm_containers(state: &Arc<DaemonState>) {
    let idle_limit = Duration::from_secs(state.config.warm_idle_secs);

    let expired_kokoro = {
        let mut guard = state.warm_kokoro.lock().await;
        if guard
            .as_ref()
            .is_some_and(|w| w.last_used.elapsed() >= idle_limit)
        {
            guard.take()
        } else {
            None
        }
    };
    if let Some(worker) = expired_kokoro {
        info!(container = %worker.container_name, "reaping idle warm Kokoro TTS container");
        destroy_warm_kokoro(worker).await;
    }

    let expired_slots: Vec<WarmPoolSlot> = {
        let mut pool = state.warm_pool.lock().await;
        let mut keep = Vec::with_capacity(pool.idle.len());
        let mut reap = Vec::new();
        for slot in pool.idle.drain(..) {
            if slot.last_used.elapsed() >= idle_limit {
                reap.push(slot);
            } else {
                keep.push(slot);
            }
        }
        pool.idle = keep;
        reap
    };
    for slot in expired_slots {
        info!(container = %slot.container_name, "reaping idle warm sandbox pool container");
        destroy_warm_pool_slot(slot).await;
    }
}

async fn shutdown_warm_containers(state: &Arc<DaemonState>) {
    let kokoro = { state.warm_kokoro.lock().await.take() };
    if let Some(worker) = kokoro {
        destroy_warm_kokoro(worker).await;
    }
    let slots: Vec<WarmPoolSlot> = {
        let mut pool = state.warm_pool.lock().await;
        std::mem::take(&mut pool.idle)
    };
    for slot in slots {
        destroy_warm_pool_slot(slot).await;
    }
}

async fn spawn_warm_kokoro(config: &DaemonConfig) -> Result<WarmKokoroWorker> {
    let slot_id = random_hex::<8>()?;
    let container_name = format!("vivy-sbx-kokoro-{slot_id}");
    let work_dir = config.runs_dir().join(format!("kokoro-{slot_id}"));
    ensure_dir_accessible(&work_dir).await?;
    ensure_dir_accessible(&work_dir.join("inputs")).await?;
    ensure_dir_accessible(&work_dir.join("out")).await?;

    let mut cmd = Command::new("docker");
    apply_hardened_docker_base(&mut cmd, config, &container_name, &work_dir, false);
    cmd.args(["--network", "none"]);
    apply_hardened_docker_env(&mut cmd);
    cmd.arg(&config.image)
        .args(["/opt/venv/bin/python3", "-u", "-c", TRUSTED_KOKORO_LOOP])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("spawning warm Kokoro TTS container")?;
    let stdin = child.stdin.take().context("missing warm Kokoro stdin")?;
    let stdout_pipe = child.stdout.take().context("missing warm Kokoro stdout")?;
    let stderr_pipe = child.stderr.take().context("missing warm Kokoro stderr")?;
    let mut stdout = BufReader::new(stdout_pipe);
    let stderr_task = tokio::spawn(read_capped(stderr_pipe, MAX_STREAM_CAPTURE_BYTES));

    let mut ready_line = String::new();
    let ready_res =
        tokio::time::timeout(WARM_KOKORO_BOOT_TIMEOUT, stdout.read_line(&mut ready_line)).await;
    let ready_ok = match ready_res {
        Ok(Ok(n)) if n > 0 => {
            serde_json::from_str::<serde_json::Value>(ready_line.trim())
                .ok()
                .and_then(|v| v.get("ready").and_then(|r| r.as_bool()))
                == Some(true)
        }
        _ => false,
    };
    if !ready_ok {
        let _ = child.kill().await;
        let _ = tokio::time::timeout(DOCKER_CHILD_REAP_TIMEOUT, child.wait()).await;
        let (stderr_bytes, _) = stderr_task.await.unwrap_or_default();
        docker_force_remove(&container_name).await;
        let _ = std::fs::remove_dir_all(&work_dir);
        let err_msg = String::from_utf8_lossy(&stderr_bytes);
        bail!(
            "warm Kokoro TTS worker failed to become ready: {}",
            err_msg.trim()
        );
    }

    Ok(WarmKokoroWorker {
        container_name,
        work_dir,
        child,
        stdin,
        stdout,
        stderr_task,
        last_used: Instant::now(),
    })
}

async fn try_acquire_warm_pool_slot(
    state: &Arc<DaemonState>,
) -> Option<(WarmPoolSlot, WarmPoolActiveGuard)> {
    let lease = {
        let mut pool = state.warm_pool.lock().await;
        if let Some(slot) = pool.idle.pop() {
            pool.active_count += 1;
            Some(WarmSlotLease::Existing(slot))
        } else if pool.idle.len() + pool.active_count < state.config.warm_pool_size {
            pool.active_count += 1;
            Some(WarmSlotLease::New)
        } else {
            None
        }
    }?;

    let guard = WarmPoolActiveGuard {
        state: Arc::clone(state),
        released: false,
    };

    match lease {
        WarmSlotLease::Existing(slot) => Some((slot, guard)),
        WarmSlotLease::New => match spawn_warm_pool_slot(&state.config).await {
            Ok(slot) => Some((slot, guard)),
            Err(err) => {
                warn!(
                    "failed to spawn warm sandbox pool container; falling back to cold run: {err:#}"
                );
                guard.release().await;
                None
            }
        },
    }
}

async fn spawn_warm_pool_slot(config: &DaemonConfig) -> Result<WarmPoolSlot> {
    let slot_id = random_hex::<8>()?;
    let container_name = format!("vivy-sbx-warm-{slot_id}");
    let work_dir = config.runs_dir().join(format!("warm-{slot_id}"));
    ensure_dir_accessible(&work_dir).await?;
    ensure_dir_accessible(&work_dir.join("inputs")).await?;
    ensure_dir_accessible(&work_dir.join("out")).await?;

    let mut cmd = Command::new("docker");
    apply_hardened_docker_base(&mut cmd, config, &container_name, &work_dir, true);
    cmd.args(["--network", "none"]);
    apply_hardened_docker_env(&mut cmd);
    cmd.arg(&config.image)
        .args([
            "/bin/sh",
            "-c",
            "trap 'exit 0' TERM INT; while :; do sleep 3600; done",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .context("timed out starting warm sandbox pool container")?
        .context("spawning warm sandbox pool container")?;
    if !out.status.success() {
        docker_force_remove(&container_name).await;
        let _ = std::fs::remove_dir_all(&work_dir);
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("warm sandbox container failed to start: {}", err.trim());
    }

    Ok(WarmPoolSlot {
        container_name,
        work_dir,
        last_used: Instant::now(),
    })
}

async fn handle_run_tts(
    state: Arc<DaemonState>,
    job: TtsJob,
    stream: &mut UnixStream,
) -> Result<()> {
    let rel_out = sanitize_rel_path(&job.output)?;
    let out_rel_str = rel_out.to_string_lossy().into_owned();
    let timeout_secs = job.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
    let job_id = random_hex::<8>()?;
    let req_id = job
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&job_id)
        .to_string();
    let span = info_span!("sandbox_run_tts", %req_id, %job_id, user = %job.user_id);

    async move {
        let _user_guard = state.acquire_user_slot(&job.user_id)?;
        let _global_permit = tokio::time::timeout(
            Duration::from_secs(15),
            Arc::clone(&state.global_slots).acquire_owned(),
        )
        .await
        .context("sandbox is busy (all execution slots are in use); try again in a few seconds")?
        .context("sandbox semaphore closed")?;
        state.active_jobs.fetch_add(1, Ordering::Relaxed);
        let _active_guard = ActiveJobGuard {
            state: Arc::clone(&state),
        };

        if !state.config.warm_kokoro {
            let out_container_path = format!("/work/out/{out_rel_str}");
            let script = format!(
                "import vivy_tts\n\
                 text = {}\n\
                 voice = {}\n\
                 out_path = {}\n\
                 vivy_tts.speak(text, out_path, voice=voice)\n",
                serde_json::to_string(&job.text)?,
                serde_json::to_string(&job.voice)?,
                serde_json::to_string(&out_container_path)?,
            );
            let run_req = RunRequest {
                user_id: job.user_id,
                workspace_id: None,
                language: Language::Python,
                code: script,
                stdin_text: None,
                network: false,
                timeout_secs,
                inputs: Vec::new(),
                fetch_outputs: vec![out_rel_str],
                expect_page: false,
                request_id: Some(req_id),
            };
            return execute_run_request(state, run_req, Vec::new(), stream).await;
        }

        let started = Instant::now();
        let mut guard = state.warm_kokoro.lock().await;
        if guard.is_none() {
            *guard = Some(spawn_warm_kokoro(&state.config).await?);
        }

        let mut worker = guard.take().expect("warm kokoro worker initialized");
        let work_dir = worker.work_dir.clone();
        if let Err(err) =
            tokio::task::spawn_blocking(move || wipe_host_work_dir_contents(&work_dir))
                .await
                .context("warm kokoro pre-wipe failed")
                .and_then(|r| r)
        {
            destroy_warm_kokoro(worker).await;
            return Err(err);
        }

        let payload = serde_json::json!({
            "text": job.text,
            "voice": job.voice,
            "output": out_rel_str,
        })
        .to_string();

        struct TtsExecOutcome {
            exit_code: i32,
            timed_out: bool,
            stderr: String,
            fetched_files: Vec<(OutputFileMeta, std::fs::File)>,
            output_files: Vec<OutputFileMeta>,
        }

        let tts_res: Result<TtsExecOutcome> = async {
            worker
                .stdin
                .write_all(payload.as_bytes())
                .await
                .context("writing job to warm Kokoro worker")?;
            worker.stdin.write_all(b"\n").await?;
            worker.stdin.flush().await?;

            let mut resp_line = String::new();
            match tokio::time::timeout(
                Duration::from_secs(timeout_secs),
                worker.stdout.read_line(&mut resp_line),
            )
            .await
            {
                Ok(Ok(0)) => bail!("warm Kokoro worker exited unexpectedly"),
                Ok(Ok(_)) => {}
                Ok(Err(err)) => bail!("reading warm Kokoro worker response: {err:#}"),
                Err(_) => {
                    return Ok(TtsExecOutcome {
                        exit_code: -1,
                        timed_out: true,
                        stderr: String::new(),
                        fetched_files: Vec::new(),
                        output_files: Vec::new(),
                    });
                }
            }

            let parsed: serde_json::Value = serde_json::from_str(resp_line.trim())
                .context("decoding warm Kokoro worker JSON")?;
            if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                let err_msg = parsed
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Kokoro TTS failed")
                    .to_string();
                return Ok(TtsExecOutcome {
                    exit_code: 1,
                    timed_out: false,
                    stderr: err_msg,
                    fetched_files: Vec::new(),
                    output_files: Vec::new(),
                });
            }

            let out_dir = worker.work_dir.join("out");
            let output_files = list_regular_files_no_symlinks(&out_dir)?;
            let (file, size) = open_file_no_follow_at(&out_dir, &rel_out).with_context(|| {
                format!(
                    "TTS output '/work/out/{}' not accessible",
                    rel_out.display()
                )
            })?;
            if size > MAX_OUTPUT_FILE_BYTES {
                bail!("TTS output '{}' exceeds size limit", rel_out.display());
            }
            let meta = OutputFileMeta {
                path: out_rel_str.clone(),
                size,
            };
            Ok(TtsExecOutcome {
                exit_code: 0,
                timed_out: false,
                stderr: String::new(),
                fetched_files: vec![(meta, file)],
                output_files,
            })
        }
        .await;

        let duration_ms = started.elapsed().as_millis() as u64;
        match tts_res {
            Ok(TtsExecOutcome {
                exit_code: 0,
                timed_out: false,
                fetched_files,
                output_files,
                ..
            }) => {
                let resp = RunResponse {
                    exit_code: 0,
                    timed_out: false,
                    duration_ms,
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    output_files,
                    fetched_files: fetched_files.iter().map(|(m, _)| m.clone()).collect(),
                    page_files: Vec::new(),
                    network_hosts: Vec::new(),
                    blocked_requests: 0,
                    network_bytes: 0,
                };
                let stream_res = stream_run_response(stream, resp, fetched_files).await;
                let work_dir = worker.work_dir.clone();
                let wipe_ok =
                    tokio::task::spawn_blocking(move || wipe_host_work_dir_contents(&work_dir))
                        .await
                        .is_ok_and(|r| r.is_ok());
                if stream_res.is_ok() && wipe_ok {
                    worker.last_used = Instant::now();
                    *guard = Some(worker);
                } else {
                    destroy_warm_kokoro(worker).await;
                }
                stream_res
            }
            Ok(TtsExecOutcome {
                exit_code,
                timed_out,
                stderr,
                ..
            }) => {
                destroy_warm_kokoro(worker).await;
                let resp = RunResponse {
                    exit_code,
                    timed_out,
                    duration_ms,
                    stdout: String::new(),
                    stderr,
                    stdout_truncated: false,
                    stderr_truncated: false,
                    output_files: Vec::new(),
                    fetched_files: Vec::new(),
                    page_files: Vec::new(),
                    network_hosts: Vec::new(),
                    blocked_requests: 0,
                    network_bytes: 0,
                };
                write_frame(stream, &DaemonResponse::Run(resp)).await?;
                stream.flush().await?;
                Ok(())
            }
            Err(err) => {
                destroy_warm_kokoro(worker).await;
                Err(err)
            }
        }
    }
    .instrument(span)
    .await
}

struct WorkspaceRunInvalidationGuard {
    state: Arc<DaemonState>,
    ws_id: String,
}

impl Drop for WorkspaceRunInvalidationGuard {
    fn drop(&mut self) {
        self.state.invalidate_workspace_usage(&self.ws_id);
    }
}

async fn stream_run_response(
    stream: &mut UnixStream,
    resp: RunResponse,
    files: Vec<(OutputFileMeta, std::fs::File)>,
) -> Result<()> {
    write_frame(stream, &DaemonResponse::Run(resp)).await?;
    for (meta, std_file) in files {
        let file = tokio::fs::File::from_std(std_file);
        let mut limited = file.take(meta.size);
        let copied = tokio::io::copy(&mut limited, stream).await?;
        if copied != meta.size {
            bail!(
                "output '{}' changed size while streaming ({copied}/{})",
                meta.path,
                meta.size
            );
        }
    }
    stream.flush().await?;
    Ok(())
}

async fn handle_run(
    state: Arc<DaemonState>,
    req: RunRequest,
    stream: &mut UnixStream,
) -> Result<()> {
    if let Some(ws) = &req.workspace_id {
        validate_workspace_id(ws)?;
    }
    if req.network && state.config.proxy_bind.is_none() {
        bail!("sandbox network access is disabled on this host");
    }

    // Validate streamed input declarations before acquiring slots.
    let mut total_in: u64 = 0;
    let mut clean_inputs = Vec::with_capacity(req.inputs.len());
    for inp in &req.inputs {
        let rel = sanitize_rel_path(&inp.name)?;
        if inp.size > MAX_INPUT_FILE_BYTES {
            bail!(
                "input '{}' exceeds {} byte limit",
                rel.display(),
                MAX_INPUT_FILE_BYTES
            );
        }
        total_in = total_in.saturating_add(inp.size);
        if total_in > MAX_TOTAL_INPUT_BYTES {
            bail!("total input bytes exceed {MAX_TOTAL_INPUT_BYTES}");
        }
        clean_inputs.push((rel, inp.size));
    }

    let mut clean_fetch = Vec::with_capacity(req.fetch_outputs.len());
    for out in &req.fetch_outputs {
        clean_fetch.push(sanitize_rel_path(out)?);
    }

    let mut staged_mem: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(clean_inputs.len());
    for (rel, size) in clean_inputs {
        let mut buf = vec![0u8; size as usize];
        let mut limited = stream.take(size);
        let copied = tokio::time::timeout(INPUT_STREAM_TIMEOUT, limited.read_exact(&mut buf))
            .await
            .with_context(|| format!("timed out streaming input '{}'", rel.display()))?;
        match copied {
            Ok(n) if n as u64 == size => {}
            Ok(_) | Err(_) => bail!(
                "unexpected EOF while streaming input '{}' ({size} bytes expected)",
                rel.display()
            ),
        }
        staged_mem.push((rel, buf));
    }

    // Enforce per-user and global concurrency caps.
    let _user_guard = state.acquire_user_slot(&req.user_id)?;
    let _global_permit = tokio::time::timeout(
        Duration::from_secs(15),
        Arc::clone(&state.global_slots).acquire_owned(),
    )
    .await
    .context("sandbox is busy (all execution slots are in use); try again in a few seconds")?
    .context("sandbox semaphore closed")?;
    state.active_jobs.fetch_add(1, Ordering::Relaxed);
    let _active_guard = ActiveJobGuard {
        state: Arc::clone(&state),
    };

    execute_run_request_with_clean_fetch(state, req, staged_mem, clean_fetch, stream).await
}

async fn execute_run_request(
    state: Arc<DaemonState>,
    req: RunRequest,
    staged_mem: Vec<(PathBuf, Vec<u8>)>,
    stream: &mut UnixStream,
) -> Result<()> {
    let mut clean_fetch = Vec::with_capacity(req.fetch_outputs.len());
    for out in &req.fetch_outputs {
        clean_fetch.push(sanitize_rel_path(out)?);
    }
    execute_run_request_with_clean_fetch(state, req, staged_mem, clean_fetch, stream).await
}

async fn execute_run_request_with_clean_fetch(
    state: Arc<DaemonState>,
    req: RunRequest,
    staged_mem: Vec<(PathBuf, Vec<u8>)>,
    clean_fetch: Vec<PathBuf>,
    stream: &mut UnixStream,
) -> Result<()> {
    let job_id = random_hex::<8>()?;
    let req_id = req
        .request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&job_id)
        .to_string();
    let span = info_span!(
        "sandbox_run",
        %req_id,
        %job_id,
        user = %req.user_id,
        lang = req.language.as_str()
    );

    async move {
        // Warm 1-slot `--network=none` Python pool fast path for isolated ephemeral jobs.
        if is_warm_pool_eligible(&req)
            && state.config.warm_pool_size > 0
            && let Some((mut slot, active_guard)) = try_acquire_warm_pool_slot(&state).await
        {
            let run_res = execute_in_warm_slot(
                &state,
                &req,
                &job_id,
                &mut slot,
                &staged_mem,
                &clean_fetch,
                stream,
            )
            .await;
            let keep_slot = match &run_res {
                Ok(true) => wipe_warm_slot_between_jobs(&slot).await.is_ok(),
                _ => false,
            };
            if keep_slot {
                slot.last_used = Instant::now();
                let mut pool = state.warm_pool.lock().await;
                pool.idle.push(slot);
                drop(pool);
                active_guard.release().await;
            } else {
                destroy_warm_pool_slot(slot).await;
                active_guard.release().await;
            }
            return run_res.map(|_| ());
        }

        let run_dir = state.config.runs_dir().join(&job_id);
        let _run_cleanup = TempDirGuard(run_dir.clone());
        let inputs_dir = run_dir.join("inputs");
        let out_dir = run_dir.join("out");
        let page_dir = out_dir.join("page");
        ensure_dir_accessible(&run_dir).await?;
        ensure_dir_accessible(&inputs_dir).await?;
        ensure_dir_accessible(&out_dir).await?;
        if req.expect_page {
            ensure_dir_accessible(&page_dir).await?;
        }

        for (rel, bytes) in staged_mem {
            let dest = inputs_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&dest, bytes).await?;
            let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644));
        }

        // Serialize persistent workspace access against host-side `sandbox_workspace` ops.
        let _ws_guard = if let Some(ws_id) = &req.workspace_id {
            Some(
                tokio::time::timeout(
                    Duration::from_secs(15),
                    state.workspace_lock(ws_id).lock_owned(),
                )
                .await
                .context("workspace is busy with another operation; try again shortly")?,
            )
        } else {
            None
        };

        // Prepare persistent workspace (if requested), enforcing quota.
        let (workspace_mount, _ws_invalidation_guard) = if let Some(ws_id) = &req.workspace_id {
            let ws_dir = state.config.workspaces_dir().join(ws_id);
            ensure_dir_accessible(&ws_dir).await?;
            let read_only = match state.get_or_measure_workspace_usage(ws_id, &ws_dir).await {
                Ok(used) => {
                    let ro = used >= state.config.workspace_quota_bytes;
                    if ro {
                        warn!(
                            workspace = ws_id,
                            used,
                            quota = state.config.workspace_quota_bytes,
                            "workspace is over quota; mounting /workspace read-only"
                        );
                    }
                    ro
                }
                Err(err) => {
                    // Fail closed: an unreadable directory inside `/workspace` must not bypass quota.
                    warn!(
                        workspace = ws_id,
                        "couldn't measure workspace size ({err:#}); mounting /workspace read-only"
                    );
                    true
                }
            };
            let inv_guard = (!read_only).then(|| WorkspaceRunInvalidationGuard {
                state: Arc::clone(&state),
                ws_id: ws_id.clone(),
            });
            (Some((ws_dir, read_only)), inv_guard)
        } else {
            (None, None)
        };

        // Write the script file into `/work/.vivy_run_script` (mode 0644).
        let script_ext = match req.language {
            Language::Bash => "sh",
            Language::Python => "py",
            Language::Node => "mjs",
        };
        let script_name = format!(".vivy_run_script.{script_ext}");
        let script_host_path = run_dir.join(&script_name);
        tokio::fs::write(&script_host_path, req.code.as_bytes()).await?;
        std::fs::set_permissions(&script_host_path, std::fs::Permissions::from_mode(0o644))?;

        // Register per-job proxy credentials if network access was requested.
        let proxy_session = if req.network {
            Some(state.register_proxy_token()?)
        } else {
            None
        };

        let container_name = format!("vivy-sbx-{job_id}");
        let timeout_secs = req.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);

        let mut cmd = Command::new("docker");
        apply_hardened_docker_base(&mut cmd, &state.config, &container_name, &run_dir, false);

        if let Some((ws_dir, read_only)) = &workspace_mount {
            let ro = if *read_only { ",readonly" } else { "" };
            cmd.args([
                "--mount",
                &format!("type=bind,src={},dst=/workspace{ro}", ws_dir.display()),
            ]);
        }

        if let Some((token, _, _)) = &proxy_session {
            let proxy_host = state
                .config
                .proxy_url_host
                .as_deref()
                .unwrap_or("172.30.0.1:3128");
            let proxy_url = format!("http://job:{token}@{proxy_host}");
            cmd.args(["--network", &state.config.internal_network])
                .args(["-e", &format!("HTTP_PROXY={proxy_url}")])
                .args(["-e", &format!("HTTPS_PROXY={proxy_url}")])
                .args(["-e", &format!("http_proxy={proxy_url}")])
                .args(["-e", &format!("https_proxy={proxy_url}")])
                .args(["-e", "NO_PROXY="]);
        } else {
            cmd.args(["--network", "none"]);
        }

        apply_hardened_docker_env(&mut cmd);
        cmd.arg(&state.config.image);

        let container_script = format!("/work/{script_name}");
        match req.language {
            Language::Bash => {
                cmd.args(["/bin/bash", &container_script]);
            }
            Language::Python => {
                cmd.args(["/opt/venv/bin/python3", &container_script]);
            }
            Language::Node => {
                cmd.args(["/usr/bin/node", &container_script]);
            }
        }

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let started = Instant::now();
        let mut child = cmd
            .spawn()
            .context("spawning docker run for sandbox container")?;

        // Feed optional stdin_text, then close stdin so scripts reading EOF finish cleanly.
        if let Some(mut stdin) = child.stdin.take() {
            let text = req.stdin_text.clone();
            tokio::spawn(async move {
                if let Some(s) = text {
                    let _ = stdin.write_all(s.as_bytes()).await;
                }
                let _ = stdin.shutdown().await;
            });
        }

        let stdout_pipe = child.stdout.take().context("missing stdout")?;
        let stderr_pipe = child.stderr.take().context("missing stderr")?;
        let stdout_task = tokio::spawn(read_capped(stdout_pipe, MAX_STREAM_CAPTURE_BYTES));
        let stderr_task = tokio::spawn(read_capped(stderr_pipe, MAX_STREAM_CAPTURE_BYTES));

        let (exit_code, timed_out) =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
                Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
                Ok(Err(err)) => bail!("waiting on sandbox container: {err:#}"),
                Err(_) => {
                    warn!(
                        container = %container_name,
                        user = %req.user_id,
                        timeout_secs,
                        "sandbox job timed out; force-removing container"
                    );
                    docker_force_remove(&container_name).await;
                    let _ = child.kill().await;
                    if tokio::time::timeout(DOCKER_CHILD_REAP_TIMEOUT, child.wait())
                        .await
                        .is_err()
                    {
                        warn!(container = %container_name, "timed out reaping docker CLI child");
                    }
                    (-1, true)
                }
            };

        let duration_ms = started.elapsed().as_millis() as u64;
        let (stdout_bytes, stdout_truncated) = stdout_task.await.unwrap_or_default();
        let (stderr_bytes, stderr_truncated) = stderr_task.await.unwrap_or_default();
        let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

        // Collect metadata of all regular non-symlink files in `/work/out`.
        let output_files = list_regular_files_no_symlinks(&out_dir)?;
        let fetched_files = collect_fetched_files_no_symlinks(&out_dir, &clean_fetch)?;

        // When `expect_page` was requested, safely collect all regular non-symlink files from
        // `/work/out/page/` (opened via `openat` + `O_NOFOLLOW | O_NONBLOCK`).
        let page_files = if req.expect_page {
            collect_page_files_no_symlinks(&page_dir, MAX_PAGE_FILES, MAX_PAGE_BYTES)?
        } else {
            Vec::new()
        };

        let (network_hosts, blocked_requests, network_bytes) = proxy_session
            .as_ref()
            .map(|(_, job, _)| job.summary())
            .unwrap_or_default();

        info!(
            job_id,
            user = %req.user_id,
            lang = req.language.as_str(),
            network = req.network,
            exit_code,
            timed_out,
            duration_ms,
            outputs = output_files.len(),
            fetched = fetched_files.len(),
            page_files = page_files.len(),
            net_hosts = network_hosts.len(),
            net_blocked = blocked_requests,
            net_bytes = network_bytes,
            "sandbox job finished"
        );

        let resp = RunResponse {
            exit_code,
            timed_out,
            duration_ms,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            output_files,
            fetched_files: fetched_files.iter().map(|(m, _)| m.clone()).collect(),
            page_files: page_files.iter().map(|(m, _)| m.clone()).collect(),
            network_hosts,
            blocked_requests,
            network_bytes,
        };

        let all_files = fetched_files.into_iter().chain(page_files).collect();
        stream_run_response(stream, resp, all_files).await
    }
    .instrument(span)
    .await
}

async fn execute_in_warm_slot(
    _state: &Arc<DaemonState>,
    req: &RunRequest,
    job_id: &str,
    slot: &mut WarmPoolSlot,
    staged_mem: &[(PathBuf, Vec<u8>)],
    clean_fetch: &[PathBuf],
    stream: &mut UnixStream,
) -> Result<bool> {
    let work_dir = slot.work_dir.clone();
    tokio::task::spawn_blocking(move || wipe_host_work_dir_contents(&work_dir))
        .await
        .context("warm slot pre-wipe task failed")??;

    let inputs_dir = slot.work_dir.join("inputs");
    let out_dir = slot.work_dir.join("out");
    for (rel, bytes) in staged_mem {
        let dest = inputs_dir.join(rel);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(&dest, bytes).await?;
        let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644));
    }

    let script_name = ".vivy_run_script.py";
    let script_host_path = slot.work_dir.join(script_name);
    tokio::fs::write(&script_host_path, req.code.as_bytes()).await?;
    std::fs::set_permissions(&script_host_path, std::fs::Permissions::from_mode(0o644))?;

    let timeout_secs = req.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
    let mut cmd = Command::new("docker");
    cmd.env("DOCKER_CONFIG", "/tmp")
        .args([
            "exec",
            "-i",
            &slot.container_name,
            "/opt/venv/bin/python3",
            "/work/.vivy_run_script.py",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .context("spawning docker exec inside warm sandbox container")?;
    if let Some(mut stdin) = child.stdin.take() {
        let text = req.stdin_text.clone();
        tokio::spawn(async move {
            if let Some(s) = text {
                let _ = stdin.write_all(s.as_bytes()).await;
            }
            let _ = stdin.shutdown().await;
        });
    }

    let stdout_pipe = child.stdout.take().context("missing warm exec stdout")?;
    let stderr_pipe = child.stderr.take().context("missing warm exec stderr")?;
    let stdout_task = tokio::spawn(read_capped(stdout_pipe, MAX_STREAM_CAPTURE_BYTES));
    let stderr_task = tokio::spawn(read_capped(stderr_pipe, MAX_STREAM_CAPTURE_BYTES));

    let (exit_code, timed_out) =
        match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
            Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
            Ok(Err(err)) => bail!("waiting on warm sandbox exec: {err:#}"),
            Err(_) => {
                warn!(
                    container = %slot.container_name,
                    user = %req.user_id,
                    timeout_secs,
                    "warm sandbox job timed out; recycling container"
                );
                let _ = child.kill().await;
                let _ = tokio::time::timeout(DOCKER_CHILD_REAP_TIMEOUT, child.wait()).await;
                (-1, true)
            }
        };

    let duration_ms = started.elapsed().as_millis() as u64;
    let (stdout_bytes, stdout_truncated) = stdout_task.await.unwrap_or_default();
    let (stderr_bytes, stderr_truncated) = stderr_task.await.unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    let output_files = list_regular_files_no_symlinks(&out_dir)?;
    let fetched_files = collect_fetched_files_no_symlinks(&out_dir, clean_fetch)?;

    info!(
        job_id,
        warm_container = %slot.container_name,
        user = %req.user_id,
        lang = req.language.as_str(),
        exit_code,
        timed_out,
        duration_ms,
        outputs = output_files.len(),
        fetched = fetched_files.len(),
        "warm sandbox job finished"
    );

    let resp = RunResponse {
        exit_code,
        timed_out,
        duration_ms,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        output_files,
        fetched_files: fetched_files.iter().map(|(m, _)| m.clone()).collect(),
        page_files: Vec::new(),
        network_hosts: Vec::new(),
        blocked_requests: 0,
        network_bytes: 0,
    };

    stream_run_response(stream, resp, fetched_files).await?;
    Ok(exit_code == 0 && !timed_out)
}

fn collect_fetched_files_no_symlinks(
    out_dir: &Path,
    clean_fetch: &[PathBuf],
) -> Result<Vec<(OutputFileMeta, std::fs::File)>> {
    let mut fetched_files: Vec<(OutputFileMeta, std::fs::File)> = Vec::new();
    let mut total_out: u64 = 0;
    for rel in clean_fetch {
        let (file, size) = open_file_no_follow_at(out_dir, rel)
            .with_context(|| format!("output file '/work/out/{}' not accessible", rel.display()))?;
        if size > MAX_OUTPUT_FILE_BYTES {
            bail!(
                "output '{}' is too large ({size} bytes, max {MAX_OUTPUT_FILE_BYTES})",
                rel.display()
            );
        }
        total_out = total_out.saturating_add(size);
        if total_out > MAX_TOTAL_OUTPUT_BYTES {
            bail!("total fetched outputs exceed {MAX_TOTAL_OUTPUT_BYTES} bytes");
        }
        fetched_files.push((
            OutputFileMeta {
                path: rel.to_string_lossy().into_owned(),
                size,
            },
            file,
        ));
    }
    Ok(fetched_files)
}

/// Reads up to `limit` bytes from `reader`, draining any excess so the child process never
/// blocks on a full pipe.
async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < limit {
                    let take = (limit - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (out, truncated)
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        make_tree_writable_no_symlinks(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs the container under `vivy-sandboxd`'s own unprivileged UID:GID so host workspace
/// operations (`list`, `read`, `write`, `delete`) and `runs/` cleanup share ownership with
/// container-created files. Never runs containers as root (`0:0`).
fn container_uid_gid() -> String {
    // SAFETY: `geteuid` and `getegid` have no preconditions and always succeed.
    let (uid, gid) = unsafe { (geteuid(), getegid()) };
    if uid == 0 || gid == 0 {
        FALLBACK_CONTAINER_UID_GID.to_string()
    } else {
        format!("{uid}:{gid}")
    }
}

fn dir_mode_for_daemon() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { geteuid() } == 0 {
        0o777
    } else {
        0o700
    }
}

fn file_mode_for_daemon() -> u32 {
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { geteuid() } == 0 {
        0o666
    } else {
        0o600
    }
}

async fn ensure_dir_accessible(path: &Path) -> Result<()> {
    tokio::fs::create_dir_all(path).await?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(dir_mode_for_daemon()))?;
    Ok(())
}

/// Decodes a UTF-8 workspace file buffer, trimming an incomplete trailing multi-byte sequence
/// when the buffer was truncated at a byte cap.
fn decode_utf8_with_truncation(buf: Vec<u8>, truncated: bool) -> Option<String> {
    match String::from_utf8(buf) {
        Ok(s) => Some(s),
        Err(err) if truncated && err.utf8_error().error_len().is_none() => {
            let valid_up_to = err.utf8_error().valid_up_to();
            let mut bytes = err.into_bytes();
            bytes.truncate(valid_up_to);
            String::from_utf8(bytes).ok()
        }
        Err(_) => None,
    }
}

/// Restores owner `rwx` (`0o700`) on owned directories inside `root` (never following symlinks)
/// so container-created `0o555`/`0o000` subdirectories can be cleanly unlinked.
fn make_tree_writable_no_symlinks(root: &Path) {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode | 0o700));
        }
        if depth >= MAX_WALK_DEPTH {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(child_meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !child_meta.file_type().is_symlink() && child_meta.is_dir() {
                stack.push((path, depth + 1));
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod sys_flags {
    pub type ModeT = u16;
    pub const O_RDONLY: i32 = 0x0000_0000;
    pub const O_WRONLY: i32 = 0x0000_0001;
    pub const O_NONBLOCK: i32 = 0x0000_0004;
    pub const O_NOFOLLOW: i32 = 0x0000_0100;
    pub const O_CREAT: i32 = 0x0000_0200;
    pub const O_TRUNC: i32 = 0x0000_0400;
    pub const O_DIRECTORY: i32 = 0x0010_0000;
    pub const O_CLOEXEC: i32 = 0x0100_0000;
    pub const AT_REMOVEDIR: i32 = 0x0080;
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
mod sys_flags {
    pub type ModeT = u32;
    pub const O_RDONLY: i32 = 0x0000_0000;
    pub const O_WRONLY: i32 = 0o0000001;
    pub const O_CREAT: i32 = 0o0000100;
    pub const O_TRUNC: i32 = 0o0001000;
    pub const O_NONBLOCK: i32 = 0o0004000;
    pub const O_DIRECTORY: i32 = 0o0200000;
    pub const O_NOFOLLOW: i32 = 0o0400000;
    pub const O_CLOEXEC: i32 = 0o2000000;
    pub const AT_REMOVEDIR: i32 = 0x0200;
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
mod sys_flags {
    pub type ModeT = u32;
    pub const O_RDONLY: i32 = 0x0000_0000;
    pub const O_WRONLY: i32 = 0o0000001;
    pub const O_CREAT: i32 = 0o0000100;
    pub const O_TRUNC: i32 = 0o0001000;
    pub const O_NONBLOCK: i32 = 0o0004000;
    pub const O_DIRECTORY: i32 = 0o0040000;
    pub const O_NOFOLLOW: i32 = 0o0100000;
    pub const O_CLOEXEC: i32 = 0o2000000;
    pub const AT_REMOVEDIR: i32 = 0x0200;
}

unsafe extern "C" {
    fn geteuid() -> u32;
    fn getegid() -> u32;
    fn openat(dirfd: i32, pathname: *const std::ffi::c_char, flags: i32, ...) -> i32;
    fn mkdirat(dirfd: i32, pathname: *const std::ffi::c_char, mode: sys_flags::ModeT) -> i32;
    fn unlinkat(dirfd: i32, pathname: *const std::ffi::c_char, flags: i32) -> i32;
}

fn rel_c_components(rel: &Path) -> Result<Vec<CString>> {
    let mut out = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                let c = CString::new(part.as_bytes())
                    .with_context(|| format!("invalid NUL byte in '{}'", rel.display()))?;
                out.push(c);
            }
            _ => bail!("invalid relative path component in '{}'", rel.display()),
        }
    }
    if out.is_empty() {
        bail!("relative path cannot be empty");
    }
    Ok(out)
}

/// Opens the parent directory of `rel` inside `root` by traversing every directory component
/// strictly with `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`.
fn open_parent_dir_no_follow(root: &Path, rel: &Path) -> Result<(std::fs::File, CString)> {
    let mut comps = rel_c_components(rel)?;
    let leaf = comps.pop().context("empty relative path")?;
    let mut dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys_flags::O_DIRECTORY | sys_flags::O_NOFOLLOW | sys_flags::O_CLOEXEC)
        .open(root)
        .with_context(|| format!("opening root directory {}", root.display()))?;

    for comp in comps {
        // SAFETY: `dir.as_raw_fd()` is a valid open directory fd and `comp` is NUL-terminated.
        let fd = unsafe {
            openat(
                dir.as_raw_fd(),
                comp.as_ptr(),
                sys_flags::O_RDONLY
                    | sys_flags::O_DIRECTORY
                    | sys_flags::O_NOFOLLOW
                    | sys_flags::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            bail!("cannot traverse '{}': {err}", rel.display());
        }
        // SAFETY: `fd` is a newly created valid file descriptor owned solely by this `File`.
        dir = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    Ok((dir, leaf))
}

/// Opens a regular file under `root` via `openat` + `O_NOFOLLOW | O_NONBLOCK` + `fstat`
/// (`S_ISREG`), eliminating TOCTOU symlink escapes and FIFO open hangs.
fn open_file_no_follow_at(root: &Path, rel: &Path) -> Result<(std::fs::File, u64)> {
    let (parent_dir, leaf) = open_parent_dir_no_follow(root, rel)?;
    // SAFETY: `parent_dir` is a valid directory fd and `leaf` is NUL-terminated.
    let fd = unsafe {
        openat(
            parent_dir.as_raw_fd(),
            leaf.as_ptr(),
            sys_flags::O_RDONLY
                | sys_flags::O_NOFOLLOW
                | sys_flags::O_NONBLOCK
                | sys_flags::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        bail!("cannot open '{}': {err}", rel.display());
    }
    // SAFETY: `fd` is a newly opened descriptor owned by `file`.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file
        .metadata()
        .with_context(|| format!("stat failed on '{}'", rel.display()))?;
    if !meta.file_type().is_file() {
        bail!("'{}' is not a regular file", rel.display());
    }
    Ok((file, meta.len()))
}

/// Creates (or truncates) a regular file under `root`, creating intermediate directories as
/// needed via `mkdirat` + `openat(..., O_DIRECTORY | O_NOFOLLOW)` so symlinks can never be
/// traversed or overwritten across workspace boundaries.
fn create_file_no_follow_at(root: &Path, rel: &Path) -> Result<std::fs::File> {
    let mut comps = rel_c_components(rel)?;
    let leaf = comps.pop().context("empty relative path")?;
    let mut dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys_flags::O_DIRECTORY | sys_flags::O_NOFOLLOW | sys_flags::O_CLOEXEC)
        .open(root)
        .with_context(|| format!("opening root directory {}", root.display()))?;

    let dir_mode = dir_mode_for_daemon();
    for comp in comps {
        // SAFETY: `dir.as_raw_fd()` is a valid directory fd and `comp` is NUL-terminated.
        let mk_rc =
            unsafe { mkdirat(dir.as_raw_fd(), comp.as_ptr(), dir_mode as sys_flags::ModeT) };
        let created = if mk_rc == 0 {
            true
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                bail!("cannot create parent dir for '{}': {err}", rel.display());
            }
            false
        };
        // SAFETY: `dir.as_raw_fd()` is a valid directory fd and `comp` is NUL-terminated.
        let fd = unsafe {
            openat(
                dir.as_raw_fd(),
                comp.as_ptr(),
                sys_flags::O_RDONLY
                    | sys_flags::O_DIRECTORY
                    | sys_flags::O_NOFOLLOW
                    | sys_flags::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            bail!("cannot traverse '{}': {err}", rel.display());
        }
        // SAFETY: `fd` is a newly created valid directory fd owned solely by this `File`.
        dir = unsafe { std::fs::File::from_raw_fd(fd) };
        if created {
            let _ = dir.set_permissions(std::fs::Permissions::from_mode(dir_mode));
        }
    }

    let file_mode = file_mode_for_daemon();
    // SAFETY: `dir` is a valid directory fd and `leaf` is NUL-terminated. `O_NONBLOCK` ensures
    // opening a readerless FIFO fails immediately with `ENXIO` instead of hanging the workspace
    // lock forever, and `fstat` below rejects any FIFO with a reader or other non-regular file.
    let fd = unsafe {
        openat(
            dir.as_raw_fd(),
            leaf.as_ptr(),
            sys_flags::O_WRONLY
                | sys_flags::O_CREAT
                | sys_flags::O_TRUNC
                | sys_flags::O_NOFOLLOW
                | sys_flags::O_NONBLOCK
                | sys_flags::O_CLOEXEC,
            file_mode as std::ffi::c_uint,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        bail!("cannot create '{}': {err}", rel.display());
    }
    // SAFETY: `fd` is a newly opened descriptor owned solely by `file`.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file
        .metadata()
        .with_context(|| format!("stat failed on '{}'", rel.display()))?;
    if !meta.file_type().is_file() {
        bail!("'{}' is not a regular file", rel.display());
    }
    let _ = file.set_permissions(std::fs::Permissions::from_mode(file_mode));
    Ok(file)
}

/// Safely deletes a file, symlink (without following it), or directory under `root` using
/// `openat` component traversal and `unlinkat`, preventing TOCTOU symlink escapes.
fn delete_no_follow_at(root: &Path, rel: &Path) -> Result<()> {
    let (parent_dir, leaf) = open_parent_dir_no_follow(root, rel)?;
    // SAFETY: `parent_dir` is a valid open directory fd and `leaf` is NUL-terminated.
    let rc = unsafe { unlinkat(parent_dir.as_raw_fd(), leaf.as_ptr(), 0) };
    if rc == 0 {
        return Ok(());
    }
    let unlink_err = std::io::Error::last_os_error();
    if !matches!(
        unlink_err.kind(),
        std::io::ErrorKind::IsADirectory | std::io::ErrorKind::PermissionDenied
    ) {
        bail!("failed to delete '{}': {unlink_err}", rel.display());
    }

    // Verify `leaf` is actually a real directory (not a symlink or unreadable file).
    // SAFETY: `parent_dir` is a valid directory fd and `leaf` is NUL-terminated.
    let dir_fd = unsafe {
        openat(
            parent_dir.as_raw_fd(),
            leaf.as_ptr(),
            sys_flags::O_RDONLY
                | sys_flags::O_DIRECTORY
                | sys_flags::O_NOFOLLOW
                | sys_flags::O_CLOEXEC,
        )
    };
    if dir_fd < 0 {
        bail!("failed to delete '{}': {unlink_err}", rel.display());
    }
    // SAFETY: `dir_fd` is newly opened and owned by `dir_file`.
    let dir_file = unsafe { std::fs::File::from_raw_fd(dir_fd) };
    let dir_meta = dir_file.metadata()?;

    // Fast path for empty directories via `unlinkat(..., AT_REMOVEDIR)`.
    // SAFETY: `parent_dir` is a valid directory fd and `leaf` is NUL-terminated.
    if unsafe {
        unlinkat(
            parent_dir.as_raw_fd(),
            leaf.as_ptr(),
            sys_flags::AT_REMOVEDIR,
        )
    } == 0
    {
        return Ok(());
    }
    let rmdir_err = std::io::Error::last_os_error();
    if !matches!(
        rmdir_err.kind(),
        std::io::ErrorKind::DirectoryNotEmpty | std::io::ErrorKind::AlreadyExists
    ) {
        bail!(
            "failed to remove directory '{}': {rmdir_err}",
            rel.display()
        );
    }

    // Non-empty directory: verify path still points to the exact verified directory inode
    // before invoking Rust's symlink-safe `remove_dir_all`.
    let target = resolve_no_symlinks(root, rel)?;
    let path_meta = std::fs::symlink_metadata(&target)?;
    if path_meta.dev() != dir_meta.dev() || path_meta.ino() != dir_meta.ino() {
        bail!(
            "directory '{}' changed concurrently during delete",
            rel.display()
        );
    }
    drop(dir_file);
    make_tree_writable_no_symlinks(&target);
    std::fs::remove_dir_all(&target)
        .with_context(|| format!("removing directory '{}'", rel.display()))?;
    Ok(())
}

/// Walks every component of `rel` under `root`, refusing ANY symlink along the path, and
/// verifies the resolved path stays inside `root`.
fn resolve_no_symlinks(root: &Path, rel: &Path) -> Result<PathBuf> {
    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing root {}", root.display()))?;
    let mut cur = canonical_root.clone();
    for comp in rel.components() {
        cur.push(comp);
        let meta = std::fs::symlink_metadata(&cur)
            .with_context(|| format!("path '{}' does not exist", rel.display()))?;
        if meta.file_type().is_symlink() {
            bail!("symlinks are forbidden: '{}'", rel.display());
        }
    }
    let canonical_target = std::fs::canonicalize(&cur)?;
    if !canonical_target.starts_with(&canonical_root) {
        bail!("path '{}' escaped sandbox directory", rel.display());
    }
    Ok(canonical_target)
}

fn list_regular_files_no_symlinks(root: &Path) -> Result<Vec<OutputFileMeta>> {
    let mut out = Vec::new();
    walk_regular(root, root, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// Safely collects regular non-symlink files inside `/work/out/page/`, opening each file via
/// `openat` + `O_NOFOLLOW | O_NONBLOCK` and enforcing `max_files` and `max_bytes`.
fn collect_page_files_no_symlinks(
    page_dir: &Path,
    max_files: usize,
    max_bytes: u64,
) -> Result<Vec<(OutputFileMeta, std::fs::File)>> {
    let Ok(root_meta) = std::fs::symlink_metadata(page_dir) else {
        return Ok(Vec::new());
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Ok(Vec::new());
    }
    let listed = list_regular_files_no_symlinks(page_dir)?;
    if listed.len() > max_files {
        bail!(
            "too many files in /work/out/page/ ({}, max {max_files})",
            listed.len()
        );
    }
    let mut collected = Vec::with_capacity(listed.len());
    let mut total: u64 = 0;
    for entry in listed {
        let rel = sanitize_rel_path(&entry.path)?;
        let (file, size) = open_file_no_follow_at(page_dir, &rel).with_context(|| {
            format!(
                "page file '/work/out/page/{}' not accessible",
                rel.display()
            )
        })?;
        total = total.saturating_add(size);
        if total > max_bytes {
            bail!("files in /work/out/page/ exceed size limit ({total} bytes > {max_bytes} bytes)");
        }
        collected.push((
            OutputFileMeta {
                path: rel.to_string_lossy().into_owned(),
                size,
            },
            file,
        ));
    }
    Ok(collected)
}

fn walk_regular(root: &Path, dir: &Path, out: &mut Vec<OutputFileMeta>) -> Result<()> {
    let mut queue = VecDeque::new();
    queue.push_back((dir.to_path_buf(), 0usize));
    while let Some((cur, depth)) = queue.pop_front() {
        if out.len() >= MAX_REGULAR_LIST_ENTRIES {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&cur) else {
            continue;
        };
        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        children.sort();
        for path in children {
            if out.len() >= MAX_REGULAR_LIST_ENTRIES {
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if depth < MAX_WALK_DEPTH {
                    queue.push_back((path, depth + 1));
                }
            } else if meta.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                out.push(OutputFileMeta {
                    path: rel.to_string_lossy().into_owned(),
                    size: meta.len(),
                });
            }
        }
    }
    Ok(())
}

fn dir_size_no_symlinks(root: &Path) -> Result<u64> {
    let mut total: u64 = 0;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => bail!("cannot measure directory '{}': {err}", dir.display()),
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if depth >= MAX_WALK_DEPTH {
                    bail!(
                        "directory nesting under '{}' exceeds max depth ({MAX_WALK_DEPTH})",
                        root.display()
                    );
                }
                stack.push((path, depth + 1));
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

fn existing_regular_file_size_no_follow(root: &Path, rel: &Path) -> u64 {
    let Ok(target) = resolve_no_symlinks(root, rel) else {
        return 0;
    };
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => meta.len(),
        _ => 0,
    }
}

fn measure_delete_target_no_symlinks(root: &Path, rel: &Path) -> Option<u64> {
    let Ok((parent_dir, leaf)) = open_parent_dir_no_follow(root, rel) else {
        return None;
    };
    // Inspect via openat(O_NOFOLLOW) or resolve_no_symlinks without following symlinks.
    let fd = unsafe {
        openat(
            parent_dir.as_raw_fd(),
            leaf.as_ptr(),
            sys_flags::O_RDONLY
                | sys_flags::O_NOFOLLOW
                | sys_flags::O_NONBLOCK
                | sys_flags::O_CLOEXEC,
        )
    };
    if fd >= 0 {
        let f = unsafe { std::fs::File::from_raw_fd(fd) };
        if let Ok(meta) = f.metadata() {
            if meta.is_file() {
                return Some(meta.len());
            }
            if meta.is_dir() {
                drop(f);
                if let Ok(target) = resolve_no_symlinks(root, rel) {
                    return dir_size_no_symlinks(&target).ok();
                }
            }
        }
        return None;
    }
    // Check if leaf is a symlink (which contributes 0 bytes to `dir_size_no_symlinks`).
    let mut parent_path = root.to_path_buf();
    for comp in rel.components() {
        parent_path.push(comp);
    }
    if let Ok(meta) = std::fs::symlink_metadata(&parent_path)
        && meta.file_type().is_symlink()
    {
        return Some(0);
    }
    None
}

#[cfg(test)]
fn collect_workspace_entries(root: &Path, dir: &Path, out: &mut Vec<WorkspaceEntry>) -> Result<()> {
    collect_workspace_entries_with_size(root, dir, out).map(|_| ())
}

fn collect_workspace_entries_with_size(
    root: &Path,
    dir: &Path,
    out: &mut Vec<WorkspaceEntry>,
) -> Result<(u64, bool)> {
    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing workspace root {}", root.display()))?;
    let canonical_dir = std::fs::canonicalize(dir)
        .with_context(|| format!("canonicalizing directory {}", dir.display()))?;
    if !canonical_dir.starts_with(&canonical_root) {
        bail!("directory {} is outside workspace root", dir.display());
    }
    let mut total_bytes: u64 = 0;
    let mut capped = false;
    let mut queue = VecDeque::new();
    queue.push_back((canonical_dir, 0usize));
    while let Some((cur, depth)) = queue.pop_front() {
        if out.len() > MAX_WORKSPACE_LIST_ENTRIES {
            capped = true;
            break;
        }
        let rd = std::fs::read_dir(&cur)
            .with_context(|| format!("reading directory {}", cur.display()))?;
        let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        children.sort();
        for path in children {
            if out.len() > MAX_WORKSPACE_LIST_ENTRIES {
                capped = true;
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let rel = match path.strip_prefix(&canonical_root) {
                Ok(r) => r.to_string_lossy().into_owned(),
                Err(_) => continue,
            };
            let modified_at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if meta.is_dir() {
                out.push(WorkspaceEntry {
                    path: format!("{rel}/"),
                    is_dir: true,
                    size: 0,
                    modified_at,
                });
                if depth < MAX_WALK_DEPTH {
                    queue.push_back((path, depth + 1));
                }
            } else if meta.is_file() {
                let sz = meta.len();
                total_bytes = total_bytes.saturating_add(sz);
                out.push(WorkspaceEntry {
                    path: rel,
                    is_dir: false,
                    size: sz,
                    modified_at,
                });
            }
        }
    }
    Ok((total_bytes, capped))
}

// ---------------------------------------------------------------------------
// Built-in SSRF-blocking HTTP/HTTPS proxy (bound strictly to Docker internal IP)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum HeaderReadOutcome {
    Eof,
    TooLarge,
    Lines(Vec<String>),
}

/// Reads HTTP/proxy headers strictly bounded to `max_bytes` before splitting lines so a client
/// streaming bytes without `\n` cannot OOM-kill the daemon.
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
            .context("proxy header read timed out")??;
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
    let text = std::str::from_utf8(&raw).context("proxy headers are not valid UTF-8")?;
    let lines: Vec<String> = text
        .lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .take_while(|l| !l.is_empty())
        .collect();
    Ok(HeaderReadOutcome::Lines(lines))
}

async fn handle_proxy_conn(
    state: Arc<DaemonState>,
    stream: TcpStream,
    peer: SocketAddr,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let header_lines =
        match read_http_headers_bounded(&mut reader, MAX_PROXY_HEADER_BYTES, PROXY_CONNECT_TIMEOUT)
            .await?
        {
            HeaderReadOutcome::Eof => return Ok(()),
            HeaderReadOutcome::TooLarge => {
                write_http_error(reader.get_mut(), 431, "Request Header Fields Too Large").await;
                return Ok(());
            }
            HeaderReadOutcome::Lines(lines) => lines,
        };

    let Some(req_line) = header_lines.first() else {
        return Ok(());
    };
    let mut parts = req_line.split_whitespace();
    let Some(method) = parts.next() else {
        write_http_error(reader.get_mut(), 400, "Bad Request").await;
        return Ok(());
    };
    let Some(target) = parts.next() else {
        write_http_error(reader.get_mut(), 400, "Bad Request").await;
        return Ok(());
    };

    // Authenticate per-job proxy token from Proxy-Authorization: Basic base64("job:<token>").
    let token = extract_proxy_token(&header_lines);
    let Some(job) = token.as_deref().and_then(|t| state.lookup_proxy_token(t)) else {
        write_proxy_auth_required(reader.get_mut()).await;
        return Ok(());
    };

    if !job.try_take_conn() {
        job.blocked.fetch_add(1, Ordering::Relaxed);
        warn!(%peer, target, "proxy blocked: per-job connection limit reached");
        write_http_error(reader.get_mut(), 429, "Too Many Requests").await;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        handle_proxy_connect(reader.into_inner(), job, target, peer).await
    } else {
        handle_proxy_http(reader, job, method, target, &header_lines[1..], peer).await
    }
}

fn extract_proxy_token(headers: &[String]) -> Option<String> {
    for line in headers.iter().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("proxy-authorization") {
            continue;
        }
        let val = value.trim();
        let b64 = val
            .strip_prefix("Basic ")
            .or_else(|| val.strip_prefix("basic "))?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .ok()?;
        let creds = String::from_utf8(decoded).ok()?;
        let (user, pass) = creds.split_once(':')?;
        if user == "job" && !pass.is_empty() {
            return Some(pass.to_string());
        }
    }
    None
}

async fn resolve_public_addr(host: &str, port: u16) -> Result<SocketAddr> {
    validate_proxy_host(host)?;
    let clean_host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let addrs: Vec<SocketAddr> = tokio::time::timeout(
        PROXY_CONNECT_TIMEOUT,
        tokio::net::lookup_host((clean_host.as_str(), port)),
    )
    .await
    .context("DNS resolution timed out")?
    .with_context(|| format!("resolving {clean_host}"))?
    .collect();

    if addrs.is_empty() {
        bail!("DNS returned no addresses for {clean_host}");
    }
    // Reject the host if ANY resolved address is non-public (prevents split/rebind tricks).
    for addr in &addrs {
        if !is_public_ip(addr.ip()) {
            bail!(
                "blocked SSRF target {clean_host}:{port} resolved to non-public IP {}",
                addr.ip()
            );
        }
    }
    // Prefer IPv4 when available for widest reachability.
    let chosen = addrs
        .iter()
        .copied()
        .find(|a| matches!(a.ip(), IpAddr::V4(_)))
        .unwrap_or(addrs[0]);
    Ok(chosen)
}

async fn handle_proxy_connect(
    mut client: TcpStream,
    job: Arc<ProxyJobState>,
    target: &str,
    peer: SocketAddr,
) -> Result<()> {
    let Some((host, port_str)) = split_host_port(target) else {
        write_http_error(&mut client, 400, "Bad Request").await;
        return Ok(());
    };
    let port: u16 = match port_str.parse() {
        Ok(p) => p,
        Err(_) => {
            write_http_error(&mut client, 400, "Bad Request").await;
            return Ok(());
        }
    };
    if port != 443 {
        job.blocked.fetch_add(1, Ordering::Relaxed);
        warn!(%peer, host, port, "proxy blocked CONNECT to non-443 port");
        write_http_error(&mut client, 403, "Forbidden: only port 443 allowed").await;
        return Ok(());
    }

    let addr = match resolve_public_addr(host, port).await {
        Ok(a) => a,
        Err(err) => {
            job.blocked.fetch_add(1, Ordering::Relaxed);
            warn!(%peer, host, port, "proxy blocked CONNECT: {err:#}");
            write_http_error(&mut client, 403, "Forbidden").await;
            return Ok(());
        }
    };
    job.record_host(host);

    let upstream = match tokio::time::timeout(PROXY_CONNECT_TIMEOUT, TcpStream::connect(addr)).await
    {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            warn!(host, %addr, "upstream connect failed: {err}");
            write_http_error(&mut client, 502, "Bad Gateway").await;
            return Ok(());
        }
        Err(_) => {
            write_http_error(&mut client, 504, "Gateway Timeout").await;
            return Ok(());
        }
    };

    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    relay_capped(client, upstream, job).await;
    Ok(())
}

async fn handle_proxy_http(
    mut reader: BufReader<TcpStream>,
    job: Arc<ProxyJobState>,
    method: &str,
    target: &str,
    headers: &[String],
    peer: SocketAddr,
) -> Result<()> {
    // Plain HTTP strictly allows GET and HEAD only.
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        job.blocked.fetch_add(1, Ordering::Relaxed);
        warn!(%peer, method, target, "proxy blocked non-GET/HEAD HTTP method");
        write_http_error(
            reader.get_mut(),
            405,
            "Method Not Allowed: only GET/HEAD allowed",
        )
        .await;
        return Ok(());
    }

    let Some(rest) = target.strip_prefix("http://") else {
        write_http_error(reader.get_mut(), 400, "Bad Request").await;
        return Ok(());
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match split_host_port(authority) {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(port) => (h, port),
            Err(_) => {
                write_http_error(reader.get_mut(), 400, "Bad Request").await;
                return Ok(());
            }
        },
        None => (authority, 80),
    };
    if port != 80 {
        job.blocked.fetch_add(1, Ordering::Relaxed);
        warn!(%peer, host, port, "proxy blocked HTTP to non-80 port");
        write_http_error(reader.get_mut(), 403, "Forbidden: only port 80 allowed").await;
        return Ok(());
    }

    let addr = match resolve_public_addr(host, port).await {
        Ok(a) => a,
        Err(err) => {
            job.blocked.fetch_add(1, Ordering::Relaxed);
            warn!(%peer, host, port, "proxy blocked HTTP: {err:#}");
            write_http_error(reader.get_mut(), 403, "Forbidden").await;
            return Ok(());
        }
    };
    job.record_host(host);

    let mut upstream =
        match tokio::time::timeout(PROXY_CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(s)) => s,
            Ok(Err(_)) => {
                write_http_error(reader.get_mut(), 502, "Bad Gateway").await;
                return Ok(());
            }
            Err(_) => {
                write_http_error(reader.get_mut(), 504, "Gateway Timeout").await;
                return Ok(());
            }
        };

    let mut req_buf = format!("{method} {path} HTTP/1.1\r\n");
    let mut has_host = false;
    for line in headers {
        let Some((name, _)) = line.split_once(':') else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        if lower == "proxy-authorization" || lower == "proxy-connection" || lower == "connection" {
            continue;
        }
        if lower == "host" {
            has_host = true;
        }
        req_buf.push_str(line);
        req_buf.push_str("\r\n");
    }
    if !has_host {
        req_buf.push_str(&format!("Host: {authority}\r\n"));
    }
    req_buf.push_str("Connection: close\r\n\r\n");

    upstream.write_all(req_buf.as_bytes()).await?;
    let mut client = reader.into_inner();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match tokio::time::timeout(PROXY_IDLE_TIMEOUT, upstream.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => n,
        };
        if !job.add_bytes(n as u64) {
            job.blocked.fetch_add(1, Ordering::Relaxed);
            warn!(
                host,
                "proxy aborted HTTP response: per-job byte cap exceeded"
            );
            break;
        }
        if client.write_all(&buf[..n]).await.is_err() {
            break;
        }
    }
    let _ = client.shutdown().await;
    Ok(())
}

async fn relay_capped(client: TcpStream, upstream: TcpStream, job: Arc<ProxyJobState>) {
    let (mut cr, mut cw) = client.into_split();
    let (mut ur, mut uw) = upstream.into_split();
    let job_a = Arc::clone(&job);
    let job_b = Arc::clone(&job);

    let c2u = async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = match tokio::time::timeout(PROXY_IDLE_TIMEOUT, cr.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => n,
            };
            if !job_a.add_bytes(n as u64) {
                job_a.blocked.fetch_add(1, Ordering::Relaxed);
                break;
            }
            if uw.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        let _ = uw.shutdown().await;
    };

    let u2c = async move {
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = match tokio::time::timeout(PROXY_IDLE_TIMEOUT, ur.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => n,
            };
            if !job_b.add_bytes(n as u64) {
                job_b.blocked.fetch_add(1, Ordering::Relaxed);
                break;
            }
            if cw.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        let _ = cw.shutdown().await;
    };

    tokio::join!(c2u, u2c);
}

fn split_host_port(authority: &str) -> Option<(&str, &str)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &authority[..=end + 1];
        let port = rest[end + 1..].strip_prefix(':')?;
        Some((host, port))
    } else {
        authority.rsplit_once(':')
    }
}

async fn write_proxy_auth_required(stream: &mut TcpStream) {
    let body = "407 Proxy Authentication Required\n";
    let resp = format!(
        "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"vivy-sandbox\"\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn write_http_error(stream: &mut TcpStream, code: u16, reason: &str) {
    let body = format!("{code} {reason}\n");
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_host_port_handles_ipv4_ipv6_and_domains() {
        assert_eq!(
            split_host_port("example.com:443"),
            Some(("example.com", "443"))
        );
        assert_eq!(split_host_port("[::1]:443"), Some(("[::1]", "443")));
        assert_eq!(split_host_port("example.com"), None);
    }

    #[test]
    fn extract_proxy_token_parses_basic_auth() {
        let b64 = base64::engine::general_purpose::STANDARD.encode("job:secret123");
        let headers = vec![
            "CONNECT example.com:443 HTTP/1.1".to_string(),
            format!("Proxy-Authorization: Basic {b64}"),
        ];
        assert_eq!(extract_proxy_token(&headers).as_deref(), Some("secret123"));

        let wrong_user = base64::engine::general_purpose::STANDARD.encode("other:secret123");
        let bad = vec![
            "CONNECT example.com:443 HTTP/1.1".to_string(),
            format!("Proxy-Authorization: Basic {wrong_user}"),
        ];
        assert_eq!(extract_proxy_token(&bad), None);
    }

    #[test]
    fn resolve_no_symlinks_blocks_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("out");
        std::fs::create_dir(&root).unwrap();
        let outside = dir.path().join("secret.txt");
        std::fs::write(&outside, "top-secret").unwrap();
        let ok_file = root.join("chart.png");
        std::fs::write(&ok_file, "png").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape.txt")).unwrap();

        assert!(resolve_no_symlinks(&root, Path::new("chart.png")).is_ok());
        assert!(resolve_no_symlinks(&root, Path::new("escape.txt")).is_err());
        let listed = list_regular_files_no_symlinks(&root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "chart.png");
    }

    #[test]
    fn open_file_no_follow_at_blocks_symlinks_dirs_and_fifos() {
        use std::io::Read as _;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        std::fs::write(ws.join("sub/hello.txt"), "hello world").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("leaf_link.txt")).unwrap();
        std::os::unix::fs::symlink(dir.path(), ws.join("dir_link")).unwrap();

        // Create a FIFO inside the workspace to ensure O_NONBLOCK + fstat rejects it without hanging.
        let fifo_path = ws.join("hang.fifo");
        let fifo_c = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        unsafe extern "C" {
            fn mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
        }
        assert_eq!(unsafe { mkfifo(fifo_c.as_ptr(), 0o644) }, 0);

        // Regular file opens and reads cleanly.
        let (mut f, len) = open_file_no_follow_at(&ws, Path::new("sub/hello.txt")).unwrap();
        assert_eq!(len, 11);
        let mut s = String::new();
        f.read_to_string(&mut s).unwrap();
        assert_eq!(s, "hello world");

        // Leaf symlink, intermediate symlink directory, real directory, and FIFO are all rejected.
        assert!(open_file_no_follow_at(&ws, Path::new("leaf_link.txt")).is_err());
        assert!(open_file_no_follow_at(&ws, Path::new("dir_link/outside.txt")).is_err());
        assert!(open_file_no_follow_at(&ws, Path::new("sub")).is_err());
        assert!(open_file_no_follow_at(&ws, Path::new("hang.fifo")).is_err());
    }

    #[test]
    fn delete_no_follow_at_handles_files_symlinks_dirs_and_blocks_escape() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("empty_dir")).unwrap();
        std::fs::create_dir_all(ws.join("full_dir/nested")).unwrap();
        std::fs::write(ws.join("full_dir/nested/a.txt"), "a").unwrap();
        std::fs::write(ws.join("plain.txt"), "ok").unwrap();

        let outside_dir = dir.path().join("outside");
        std::fs::create_dir(&outside_dir).unwrap();
        let outside_file = outside_dir.join("keep.txt");
        std::fs::write(&outside_file, "must-survive").unwrap();

        std::os::unix::fs::symlink(&outside_file, ws.join("link_to_file")).unwrap();
        std::os::unix::fs::symlink(&outside_dir, ws.join("link_to_dir")).unwrap();

        // Deleting a path THROUGH a symlinked parent directory must fail and leave target intact.
        assert!(delete_no_follow_at(&ws, Path::new("link_to_dir/keep.txt")).is_err());
        assert!(outside_file.exists());

        // Deleting a symlink itself removes only the symlink, never the target.
        delete_no_follow_at(&ws, Path::new("link_to_file")).unwrap();
        assert!(!ws.join("link_to_file").exists());
        assert!(outside_file.exists());

        delete_no_follow_at(&ws, Path::new("link_to_dir")).unwrap();
        assert!(!ws.join("link_to_dir").exists());
        assert!(outside_file.exists());

        // Regular file, empty dir, and non-empty dir all delete cleanly.
        delete_no_follow_at(&ws, Path::new("plain.txt")).unwrap();
        assert!(!ws.join("plain.txt").exists());
        delete_no_follow_at(&ws, Path::new("empty_dir")).unwrap();
        assert!(!ws.join("empty_dir").exists());
        delete_no_follow_at(&ws, Path::new("full_dir")).unwrap();
        assert!(!ws.join("full_dir").exists());
    }

    #[test]
    fn random_hex_generates_unique_crypto_tokens() {
        let a = random_hex::<16>().unwrap();
        let b = random_hex::<16>().unwrap();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn read_http_headers_bounded_blocks_newline_free_flood() {
        let req = b"CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\nTAIL";
        let mut reader = BufReader::new(&req[..]);
        let res = read_http_headers_bounded(&mut reader, 1024, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(
            res,
            HeaderReadOutcome::Lines(vec![
                "CONNECT example.com:443 HTTP/1.1".to_string(),
                "Host: example.com:443".to_string(),
            ])
        );
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, b"TAIL");

        let flood = vec![b'X'; 4096];
        let mut flood_reader = BufReader::new(&flood[..]);
        let res = read_http_headers_bounded(&mut flood_reader, 512, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(res, HeaderReadOutcome::TooLarge);
    }

    #[test]
    fn collect_page_files_no_symlinks_collects_nested_assets_and_enforces_limits() {
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("page");
        std::fs::create_dir_all(page.join("assets")).unwrap();
        std::fs::write(page.join("index.html"), b"<h1>Hi</h1>").unwrap();
        std::fs::write(page.join("assets/chart.png"), b"\x89PNG").unwrap();
        let outside = dir.path().join("secret.txt");
        std::fs::write(&outside, b"nope").unwrap();
        std::os::unix::fs::symlink(&outside, page.join("leak.txt")).unwrap();

        let files = collect_page_files_no_symlinks(&page, 10, 1024).unwrap();
        let names: Vec<&str> = files.iter().map(|(m, _)| m.path.as_str()).collect();
        assert_eq!(names, vec!["assets/chart.png", "index.html"]);

        // File count cap enforced.
        assert!(collect_page_files_no_symlinks(&page, 1, 1024).is_err());
        // Total byte cap enforced.
        assert!(collect_page_files_no_symlinks(&page, 10, 5).is_err());

        // Symlinked `page` root directory returns empty without following.
        let link_page = dir.path().join("page_link");
        std::os::unix::fs::symlink(&page, &link_page).unwrap();
        assert!(
            collect_page_files_no_symlinks(&link_page, 10, 1024)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn create_file_no_follow_at_creates_nested_files_and_blocks_symlinks() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, b"keep").unwrap();

        std::os::unix::fs::symlink(&secret, ws.join("leaf_link.mp3")).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("dir_link")).unwrap();

        // Nested regular file creates parent dirs and writes cleanly.
        let mut f = create_file_no_follow_at(&ws, Path::new("voice/nested/line1.mp3")).unwrap();
        f.write_all(b"ID3mp3").unwrap();
        drop(f);
        assert_eq!(
            std::fs::read(ws.join("voice/nested/line1.mp3")).unwrap(),
            b"ID3mp3"
        );

        // Overwriting an existing regular file truncates it cleanly.
        let mut f = create_file_no_follow_at(&ws, Path::new("voice/nested/line1.mp3")).unwrap();
        f.write_all(b"new").unwrap();
        drop(f);
        assert_eq!(
            std::fs::read(ws.join("voice/nested/line1.mp3")).unwrap(),
            b"new"
        );

        // Symlink leaf and symlinked parent dir are both refused without touching target.
        assert!(create_file_no_follow_at(&ws, Path::new("leaf_link.mp3")).is_err());
        assert!(create_file_no_follow_at(&ws, Path::new("dir_link/pwn.mp3")).is_err());
        assert_eq!(std::fs::read(&secret).unwrap(), b"keep");
    }

    #[test]
    fn create_file_no_follow_at_rejects_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let fifo = ws.join("trap.mp3");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo should exist on unix");
        assert!(status.success());

        // Must fail immediately (ENXIO via O_NONBLOCK) instead of deadlocking forever.
        let started = Instant::now();
        let res = create_file_no_follow_at(&ws, Path::new("trap.mp3"));
        assert!(res.is_err(), "writing to a FIFO must be refused");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "FIFO open took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn decode_utf8_with_truncation_trims_split_multibyte_codepoint() {
        // 3-byte CJK character '桜' (0xE6 0xA1 0x9C) cut after 2 bytes at cap.
        let mut bytes = "hello".as_bytes().to_vec();
        bytes.extend_from_slice(&"桜".as_bytes()[..2]);
        assert_eq!(
            decode_utf8_with_truncation(bytes.clone(), true).as_deref(),
            Some("hello")
        );
        // Without truncation, invalid trailing bytes are still rejected as binary.
        assert!(decode_utf8_with_truncation(bytes, false).is_none());
        // Interior invalid bytes (real binary) remain rejected even when truncated.
        assert!(decode_utf8_with_truncation(vec![0xFF, 0xFE, b'a'], true).is_none());
    }

    #[test]
    fn workspace_bfs_listing_preserves_root_siblings_and_symlinked_root() {
        let dir = tempfile::tempdir().unwrap();
        let real_ws = dir.path().join("real_ws");
        std::fs::create_dir_all(real_ws.join("aaa_huge")).unwrap();
        // Put 520 files inside `aaa_huge` (alphabetically first) plus a direct root sibling `zzz.txt`.
        for i in 0..520 {
            std::fs::write(real_ws.join(format!("aaa_huge/f{i:04}.txt")), b"x").unwrap();
        }
        std::fs::write(real_ws.join("zzz.txt"), b"root").unwrap();

        // Also access through a symlinked parent root (like macOS /var -> /private/var).
        let link_ws = dir.path().join("link_ws");
        std::os::unix::fs::symlink(&real_ws, &link_ws).unwrap();

        let mut entries = Vec::new();
        collect_workspace_entries(&link_ws, &link_ws, &mut entries).unwrap();
        assert!(
            entries.iter().any(|e| e.path == "zzz.txt"),
            "BFS listing must include direct root sibling zzz.txt even when aaa_huge has >500 files"
        );

        let sub_target = resolve_no_symlinks(&link_ws, Path::new("aaa_huge")).unwrap();
        let mut sub_entries = Vec::new();
        collect_workspace_entries(&link_ws, &sub_target, &mut sub_entries).unwrap();
        assert!(
            !sub_entries.is_empty(),
            "subfolder listing through symlinked state_dir must not be empty"
        );
    }

    #[test]
    fn restrictive_dir_mode_fails_quota_closed_and_deletes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let locked = ws.join("locked_sub");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("payload.bin"), vec![0u8; 64]).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Quota measurement must fail closed instead of silently reporting 0 bytes.
        assert!(
            dir_size_no_symlinks(&ws).is_err(),
            "unreadable dir must fail dir_size_no_symlinks closed"
        );

        // `make_tree_writable_no_symlinks` + `TempDirGuard` / `delete_no_follow_at` restores 0700 and deletes cleanly.
        make_tree_writable_no_symlinks(&ws);
        delete_no_follow_at(&ws, Path::new("locked_sub")).unwrap();
        assert!(!locked.exists());
    }

    fn test_daemon_state(state_dir: &Path) -> Arc<DaemonState> {
        let cfg = DaemonConfig {
            socket_path: state_dir.join("sandbox.sock"),
            state_dir: state_dir.to_path_buf(),
            image: "vivy-sandbox:latest".to_string(),
            runtime: "runsc".to_string(),
            internal_network: "vivy-sandbox-internal".to_string(),
            proxy_bind: None,
            proxy_url_host: None,
            max_concurrent: 2,
            max_per_user: 1,
            cpus: "2".to_string(),
            memory: "2g".to_string(),
            pids_limit: 256,
            workspace_quota_bytes: 1024 * 1024,
            proxy_max_conns: 60,
            proxy_max_bytes: 100 * 1024 * 1024,
            warm_kokoro: true,
            warm_pool_size: 1,
            warm_idle_secs: 900,
        };
        std::fs::create_dir_all(cfg.runs_dir()).unwrap();
        std::fs::create_dir_all(cfg.workspaces_dir()).unwrap();
        Arc::new(DaemonState::new(cfg))
    }

    async fn run_ws_op(
        state: &Arc<DaemonState>,
        ws_id: &str,
        action: WorkspaceAction,
        write_payload: Option<&[u8]>,
    ) -> (WorkspaceResponse, Vec<u8>) {
        let expect_bytes = matches!(action, WorkspaceAction::ReadBytes { .. });
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let req = WorkspaceRequest {
            workspace_id: ws_id.to_string(),
            action,
            request_id: Some("test-req".to_string()),
        };
        let st = Arc::clone(state);
        let server_task =
            tokio::spawn(async move { handle_workspace(&st, req, &mut server).await });

        if let Some(bytes) = write_payload {
            client.write_all(bytes).await.unwrap();
            client.flush().await.unwrap();
        }
        let resp = match read_frame::<_, DaemonResponse>(&mut client).await.unwrap() {
            DaemonResponse::Workspace(w) => w,
            other => panic!("unexpected response: {other:?}"),
        };
        let extra = if expect_bytes && resp.byte_size > 0 {
            let mut buf = vec![0u8; resp.byte_size as usize];
            client.read_exact(&mut buf).await.unwrap();
            buf
        } else {
            Vec::new()
        };
        server_task.await.unwrap().unwrap();
        (resp, extra)
    }

    #[tokio::test]
    async fn workspace_usage_cache_tracks_writes_overwrites_deletes_list_and_run_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_daemon_state(dir.path());
        let ws = "guild_123";

        // Initial usage is 0 and populates cache.
        let (u0, _) = run_ws_op(&state, ws, WorkspaceAction::Usage, None).await;
        assert_eq!(u0.used_bytes, 0);
        assert_eq!(state.cached_workspace_usage(ws), Some(0));

        // Write 100 bytes -> cache updates incrementally to 100.
        let (w1, _) = run_ws_op(
            &state,
            ws,
            WorkspaceAction::Write {
                path: "notes/a.txt".into(),
                size: 100,
            },
            Some(&[b'a'; 100]),
        )
        .await;
        assert_eq!(w1.used_bytes, 100);
        assert_eq!(state.cached_workspace_usage(ws), Some(100));

        // Overwrite `notes/a.txt` with 40 bytes -> cache adjusts by (40 - 100) = 40.
        let (w2, _) = run_ws_op(
            &state,
            ws,
            WorkspaceAction::Write {
                path: "notes/a.txt".into(),
                size: 40,
            },
            Some(&[b'b'; 40]),
        )
        .await;
        assert_eq!(w2.used_bytes, 40);
        assert_eq!(state.cached_workspace_usage(ws), Some(40));

        // Write another file 25 bytes -> 65.
        let (w3, _) = run_ws_op(
            &state,
            ws,
            WorkspaceAction::Write {
                path: "data/b.bin".into(),
                size: 25,
            },
            Some(&[1u8; 25]),
        )
        .await;
        assert_eq!(w3.used_bytes, 65);
        assert_eq!(state.cached_workspace_usage(ws), Some(65));

        // Stat, Read, ReadBytes, Usage all match cached 65.
        let (st_resp, _) = run_ws_op(
            &state,
            ws,
            WorkspaceAction::Stat {
                path: "notes/a.txt".into(),
            },
            None,
        )
        .await;
        assert_eq!(st_resp.used_bytes, 65);
        let (rd_resp, _) = run_ws_op(
            &state,
            ws,
            WorkspaceAction::Read {
                path: "notes/a.txt".into(),
                max_bytes: None,
            },
            None,
        )
        .await;
        assert_eq!(rd_resp.used_bytes, 65);
        assert_eq!(rd_resp.content.as_deref(), Some(&"b".repeat(40)[..]));

        // ReadBytes: wait, ReadBytes streams `byte_size` bytes after the response frame.
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let rb_req = WorkspaceRequest {
            workspace_id: ws.to_string(),
            action: WorkspaceAction::ReadBytes {
                path: "data/b.bin".into(),
                max_bytes: Some(1024),
            },
            request_id: None,
        };
        let st_clone = Arc::clone(&state);
        let srv =
            tokio::spawn(async move { handle_workspace(&st_clone, rb_req, &mut server).await });
        let rb_resp = match read_frame::<_, DaemonResponse>(&mut client).await.unwrap() {
            DaemonResponse::Workspace(w) => w,
            other => panic!("unexpected: {other:?}"),
        };
        let mut rb_buf = vec![0u8; rb_resp.byte_size as usize];
        client.read_exact(&mut rb_buf).await.unwrap();
        srv.await.unwrap().unwrap();
        assert_eq!(rb_resp.used_bytes, 65);
        assert_eq!(rb_buf, vec![1u8; 25]);

        // List invalidates nothing and computes exact usage in single walk.
        state.invalidate_workspace_usage(ws);
        assert_eq!(state.cached_workspace_usage(ws), None);
        let (list_resp, _) =
            run_ws_op(&state, ws, WorkspaceAction::List { path: None }, None).await;
        assert_eq!(list_resp.used_bytes, 65);
        assert_eq!(state.cached_workspace_usage(ws), Some(65));

        // Delete directory `notes` (40 bytes) -> cache decrements to 25.
        let (del_resp, _) = run_ws_op(
            &state,
            ws,
            WorkspaceAction::Delete {
                path: "notes".into(),
            },
            None,
        )
        .await;
        assert_eq!(del_resp.used_bytes, 25);
        assert_eq!(state.cached_workspace_usage(ws), Some(25));

        // Simulate external mutation during a container Run + WorkspaceRunInvalidationGuard drop.
        std::fs::write(
            state
                .config
                .workspaces_dir()
                .join(ws)
                .join("from_container.bin"),
            vec![7u8; 100],
        )
        .unwrap();
        {
            let _guard = WorkspaceRunInvalidationGuard {
                state: Arc::clone(&state),
                ws_id: ws.to_string(),
            };
        }
        assert_eq!(state.cached_workspace_usage(ws), None);
        let (after_run, _) = run_ws_op(&state, ws, WorkspaceAction::Usage, None).await;
        assert_eq!(after_run.used_bytes, 125);
        assert_eq!(state.cached_workspace_usage(ws), Some(125));
    }

    #[test]
    fn daemon_config_reads_sandbox_section_and_clamps_bounds() {
        let parsed: FileConfigRoot = toml::from_str(
            r#"
            [sandbox]
            warm_kokoro = false
            warm_pool_size = 99
            warm_idle_secs = 5
            "#,
        )
        .unwrap();
        let cfg = DaemonConfig::from_env_with_sandbox_section(&parsed.sandbox).unwrap();
        assert!(!cfg.warm_kokoro);
        assert_eq!(cfg.warm_pool_size, 4);
        assert_eq!(cfg.warm_idle_secs, 60);

        let defaults =
            DaemonConfig::from_env_with_sandbox_section(&FileSandboxSection::default()).unwrap();
        assert!(defaults.warm_kokoro);
        assert_eq!(defaults.warm_pool_size, 1);
        assert_eq!(defaults.warm_idle_secs, 900);
    }

    #[test]
    fn warm_pool_eligibility_enforces_strict_isolation_boundaries() {
        let base = RunRequest {
            user_id: "1".to_string(),
            workspace_id: None,
            language: Language::Python,
            code: "print(1)".to_string(),
            stdin_text: None,
            network: false,
            timeout_secs: 30,
            inputs: Vec::new(),
            fetch_outputs: Vec::new(),
            expect_page: false,
            request_id: None,
        };
        assert!(is_warm_pool_eligible(&base));

        let mut net = base.clone();
        net.network = true;
        assert!(!is_warm_pool_eligible(&net));

        let mut ws = base.clone();
        ws.workspace_id = Some("guild_1".to_string());
        assert!(!is_warm_pool_eligible(&ws));

        let mut page = base.clone();
        page.expect_page = true;
        assert!(!is_warm_pool_eligible(&page));

        let mut bash = base.clone();
        bash.language = Language::Bash;
        assert!(!is_warm_pool_eligible(&bash));

        let mut node = base;
        node.language = Language::Node;
        assert!(!is_warm_pool_eligible(&node));
    }

    #[test]
    fn trusted_kokoro_loop_never_execs_arbitrary_code() {
        assert!(!TRUSTED_KOKORO_LOOP.contains("exec("));
        assert!(!TRUSTED_KOKORO_LOOP.contains("eval("));
        assert!(TRUSTED_KOKORO_LOOP.contains("vivy_tts.speak("));
    }
}
