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

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{info, warn};

use proto::{
    DEFAULT_SOCKET_PATH, DEFAULT_WORKSPACE_QUOTA_BYTES, DaemonRequest, DaemonResponse, HealthInfo,
    Language, MAX_INPUT_FILE_BYTES, MAX_OUTPUT_FILE_BYTES, MAX_STREAM_CAPTURE_BYTES,
    MAX_TIMEOUT_SECS, MAX_TOTAL_INPUT_BYTES, MAX_TOTAL_OUTPUT_BYTES, OutputFileMeta, RunRequest,
    RunResponse, WorkspaceAction, WorkspaceEntry, WorkspaceRequest, WorkspaceResponse,
    is_public_ip, read_frame, sanitize_rel_path, validate_proxy_host, validate_workspace_id,
    write_frame,
};

const CONTAINER_UID_GID: &str = "65532:65532";
const MAX_PROXY_HEADER_BYTES: usize = 16 * 1024;
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PROXY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RECORDED_HOSTS: usize = 50;
const MAX_WORKSPACE_LIST_ENTRIES: usize = 500;
const DEFAULT_WORKSPACE_READ_BYTES: usize = 64 * 1024;
const MAX_WORKSPACE_READ_BYTES: usize = 256 * 1024;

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
}

impl DaemonConfig {
    fn from_env() -> Result<Self> {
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

struct DaemonState {
    config: DaemonConfig,
    global_slots: Arc<Semaphore>,
    active_jobs: AtomicUsize,
    per_user: Mutex<HashMap<String, usize>>,
    proxy_tokens: Mutex<HashMap<String, Arc<ProxyJobState>>>,
}

impl DaemonState {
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

    fn register_proxy_token(self: &Arc<Self>) -> (String, Arc<ProxyJobState>, ProxyTokenGuard) {
        let token = format!("{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..));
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
        (token, job, guard)
    }

    fn lookup_proxy_token(&self, token: &str) -> Option<Arc<ProxyJobState>> {
        self.proxy_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .cloned()
    }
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
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = DaemonConfig::from_env()?;
    tokio::fs::create_dir_all(config.runs_dir())
        .await
        .context("creating runs directory")?;
    tokio::fs::create_dir_all(config.workspaces_dir())
        .await
        .context("creating workspaces directory")?;

    sweep_orphans(&config).await;

    let state = Arc::new(DaemonState {
        global_slots: Arc::new(Semaphore::new(config.max_concurrent)),
        active_jobs: AtomicUsize::new(0),
        per_user: Mutex::new(HashMap::new()),
        proxy_tokens: Mutex::new(HashMap::new()),
        config: config.clone(),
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
                        let st = Arc::clone(&proxy_state);
                        tokio::spawn(async move {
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

    let _ = tokio::fs::remove_file(&config.socket_path).await;
    Ok(())
}

/// Cleans up any containers or ephemeral run dirs left behind by a previous daemon crash.
async fn sweep_orphans(config: &DaemonConfig) {
    if let Ok(out) = Command::new("docker")
        .args(["ps", "-aq", "--filter", "name=^vivy-sbx-"])
        .output()
        .await
    {
        let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        if !ids.is_empty() {
            warn!(count = ids.len(), "removing orphaned sandbox containers");
            let _ = Command::new("docker")
                .arg("rm")
                .arg("-f")
                .args(&ids)
                .status()
                .await;
        }
    }
    if let Ok(mut rd) = tokio::fs::read_dir(config.runs_dir()).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let _ = tokio::fs::remove_dir_all(entry.path()).await;
        }
    }
}

async fn handle_client(state: Arc<DaemonState>, mut stream: UnixStream) -> Result<()> {
    let req: DaemonRequest = match read_frame(&mut stream).await {
        Ok(r) => r,
        Err(err) => {
            let _ = write_frame(
                &mut stream,
                &DaemonResponse::Error {
                    message: format!("invalid request: {err:#}"),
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
            let resp = match handle_workspace(&state.config, wreq).await {
                Ok(w) => DaemonResponse::Workspace(w),
                Err(err) => DaemonResponse::Error {
                    message: format!("{err:#}"),
                },
            };
            write_frame(&mut stream, &resp).await?;
            stream.flush().await?;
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
    }
    Ok(())
}

async fn handle_workspace(
    config: &DaemonConfig,
    req: WorkspaceRequest,
) -> Result<WorkspaceResponse> {
    validate_workspace_id(&req.workspace_id)?;
    let ws_root = config.workspaces_dir().join(&req.workspace_id);
    ensure_dir_world_rw(&ws_root).await?;
    let quota = config.workspace_quota_bytes;

    match req.action {
        WorkspaceAction::Usage => {
            let used = dir_size_no_symlinks(&ws_root)?;
            Ok(WorkspaceResponse {
                used_bytes: used,
                quota_bytes: quota,
                entries: Vec::new(),
                content: None,
                truncated: false,
                deleted: false,
            })
        }
        WorkspaceAction::List { path } => {
            let target = match path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(rel) => resolve_no_symlinks(&ws_root, &sanitize_rel_path(rel)?)?,
                None => ws_root.clone(),
            };
            let mut entries = Vec::new();
            collect_workspace_entries(&ws_root, &target, &mut entries)?;
            entries.sort_by(|a, b| a.path.cmp(&b.path));
            let truncated = entries.len() > MAX_WORKSPACE_LIST_ENTRIES;
            entries.truncate(MAX_WORKSPACE_LIST_ENTRIES);
            let used = dir_size_no_symlinks(&ws_root)?;
            Ok(WorkspaceResponse {
                used_bytes: used,
                quota_bytes: quota,
                entries,
                content: None,
                truncated,
                deleted: false,
            })
        }
        WorkspaceAction::Read { path, max_bytes } => {
            let rel = sanitize_rel_path(&path)?;
            let target = resolve_no_symlinks(&ws_root, &rel)?;
            let meta = std::fs::symlink_metadata(&target)
                .with_context(|| format!("file '{}' not found in /workspace", rel.display()))?;
            if !meta.is_file() {
                bail!("'{}' is not a regular file", rel.display());
            }
            let cap = max_bytes
                .unwrap_or(DEFAULT_WORKSPACE_READ_BYTES)
                .clamp(1024, MAX_WORKSPACE_READ_BYTES);
            let mut file = tokio::fs::File::open(&target).await?;
            let mut buf = vec![0u8; cap.min(meta.len() as usize)];
            let read_n = file.read(&mut buf).await?;
            buf.truncate(read_n);
            let truncated = meta.len() > read_n as u64;
            let content = String::from_utf8(buf).map_err(|_| {
                anyhow::anyhow!(
                    "'{}' is a binary file ({} bytes); inspect or process it via sandbox_run",
                    rel.display(),
                    meta.len()
                )
            })?;
            let used = dir_size_no_symlinks(&ws_root)?;
            Ok(WorkspaceResponse {
                used_bytes: used,
                quota_bytes: quota,
                entries: Vec::new(),
                content: Some(content),
                truncated,
                deleted: false,
            })
        }
        WorkspaceAction::Delete { path } => {
            let rel = sanitize_rel_path(&path)?;
            let target = resolve_no_symlinks(&ws_root, &rel)?;
            let meta = std::fs::symlink_metadata(&target)
                .with_context(|| format!("'{}' not found in /workspace", rel.display()))?;
            if meta.file_type().is_symlink() {
                std::fs::remove_file(&target)?;
            } else if meta.is_dir() {
                tokio::fs::remove_dir_all(&target).await?;
            } else {
                tokio::fs::remove_file(&target).await?;
            }
            let used = dir_size_no_symlinks(&ws_root)?;
            Ok(WorkspaceResponse {
                used_bytes: used,
                quota_bytes: quota,
                entries: Vec::new(),
                content: None,
                truncated: false,
                deleted: true,
            })
        }
    }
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

    // Create ephemeral run dir and stream inputs immediately so client doesn't stall.
    let job_id = format!("{:016x}", fastrand::u64(..));
    let run_dir = state.config.runs_dir().join(&job_id);
    let _run_cleanup = TempDirGuard(run_dir.clone());
    let inputs_dir = run_dir.join("inputs");
    let out_dir = run_dir.join("out");
    ensure_dir_world_rw(&run_dir).await?;
    ensure_dir_world_rw(&inputs_dir).await?;
    ensure_dir_world_rw(&out_dir).await?;

    for (rel, size) in clean_inputs {
        let dest = inputs_dir.join(&rel);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = tokio::fs::File::create(&dest).await?;
        let mut limited = stream.take(size);
        let copied = tokio::io::copy(&mut limited, &mut file).await?;
        if copied != size {
            bail!(
                "unexpected EOF while streaming input '{}' ({copied}/{size} bytes)",
                rel.display()
            );
        }
        let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o644));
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

    // Prepare persistent workspace (if requested), enforcing quota.
    let workspace_mount = if let Some(ws_id) = &req.workspace_id {
        let ws_dir = state.config.workspaces_dir().join(ws_id);
        ensure_dir_world_rw(&ws_dir).await?;
        let used = dir_size_no_symlinks(&ws_dir)?;
        let read_only = used >= state.config.workspace_quota_bytes;
        if read_only {
            warn!(
                workspace = ws_id,
                used,
                quota = state.config.workspace_quota_bytes,
                "workspace is over quota; mounting /workspace read-only"
            );
        }
        Some((ws_dir, read_only))
    } else {
        None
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
        Some(state.register_proxy_token())
    } else {
        None
    };

    let container_name = format!("vivy-sbx-{job_id}");
    let timeout_secs = req.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);

    let mut cmd = Command::new("docker");
    cmd.env("DOCKER_CONFIG", "/tmp")
        .arg("run")
        .arg("--rm")
        .arg("--init")
        .arg("-i")
        .args(["--name", &container_name])
        .args(["--runtime", &state.config.runtime])
        .args(["--user", CONTAINER_UID_GID])
        .arg("--read-only")
        .args(["--cap-drop", "ALL"])
        .args(["--security-opt", "no-new-privileges:true"])
        .args(["--cpus", &state.config.cpus])
        .args(["--memory", &state.config.memory])
        .args(["--memory-swap", &state.config.memory])
        .args(["--pids-limit", &state.config.pids_limit.to_string()])
        .args(["--tmpfs", "/tmp:rw,nosuid,nodev,size=256m"])
        .args(["--tmpfs", "/dev/shm:rw,nosuid,nodev,size=256m"])
        .args([
            "--mount",
            &format!("type=bind,src={},dst=/work", run_dir.display()),
        ])
        .args(["--workdir", "/work"]);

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

    cmd.args(["-e", "HOME=/tmp"])
        .args(["-e", "TMPDIR=/tmp"])
        .args(["-e", "PYTHONUTF8=1"])
        .args(["-e", "PYTHONIOENCODING=utf-8"])
        .args(["-e", "PYTHONDONTWRITEBYTECODE=1"])
        .args(["-e", "MPLCONFIGDIR=/opt/matplotlib"])
        .args(["-e", "XDG_CACHE_HOME=/tmp/.cache"])
        .args(["-e", "XDG_CONFIG_HOME=/tmp/.config"])
        .args(["-e", "PLAYWRIGHT_BROWSERS_PATH=/opt/playwright"])
        .arg(&state.config.image);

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
                let _ = Command::new("docker")
                    .args(["rm", "-f", &container_name])
                    .status()
                    .await;
                let _ = child.kill().await;
                let _ = child.wait().await;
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

    // Resolve and stat requested fetch_outputs safely (never following symlinks!).
    let mut fetched_paths: Vec<(OutputFileMeta, PathBuf)> = Vec::new();
    let mut total_out: u64 = 0;
    for rel in clean_fetch {
        let target = resolve_no_symlinks(&out_dir, &rel)?;
        let meta = std::fs::symlink_metadata(&target)
            .with_context(|| format!("output file '/work/out/{}' not found", rel.display()))?;
        if !meta.is_file() {
            bail!("output '{}' is not a regular file", rel.display());
        }
        let size = meta.len();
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
        fetched_paths.push((
            OutputFileMeta {
                path: rel.to_string_lossy().into_owned(),
                size,
            },
            target,
        ));
    }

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
        fetched = fetched_paths.len(),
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
        fetched_files: fetched_paths.iter().map(|(m, _)| m.clone()).collect(),
        network_hosts,
        blocked_requests,
        network_bytes,
    };

    write_frame(stream, &DaemonResponse::Run(resp)).await?;
    for (meta, host_path) in fetched_paths {
        let file = tokio::fs::File::open(&host_path).await?;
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
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn ensure_dir_world_rw(path: &Path) -> Result<()> {
    tokio::fs::create_dir_all(path).await?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o777))?;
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

fn walk_regular(root: &Path, dir: &Path, out: &mut Vec<OutputFileMeta>) -> Result<()> {
    let rd = match std::fs::read_dir(dir) {
        Ok(r) => r,
        Err(_) => return Ok(()),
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
            walk_regular(root, &path, out)?;
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(OutputFileMeta {
                path: rel.to_string_lossy().into_owned(),
                size: meta.len(),
            });
        }
    }
    Ok(())
}

fn dir_size_no_symlinks(root: &Path) -> Result<u64> {
    let mut total: u64 = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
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
                stack.push(path);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

fn collect_workspace_entries(root: &Path, dir: &Path, out: &mut Vec<WorkspaceEntry>) -> Result<()> {
    let rd =
        std::fs::read_dir(dir).with_context(|| format!("reading directory {}", dir.display()))?;
    for entry in rd.flatten() {
        if out.len() > MAX_WORKSPACE_LIST_ENTRIES {
            break;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let rel = match path.strip_prefix(root) {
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
            collect_workspace_entries(root, &path, out)?;
        } else if meta.is_file() {
            out.push(WorkspaceEntry {
                path: rel,
                is_dir: false,
                size: meta.len(),
                modified_at,
            });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Built-in SSRF-blocking HTTP/HTTPS proxy (bound strictly to Docker internal IP)
// ---------------------------------------------------------------------------

async fn handle_proxy_conn(
    state: Arc<DaemonState>,
    stream: TcpStream,
    peer: SocketAddr,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let mut header_lines = Vec::new();
    let mut total_hdr = 0usize;
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(PROXY_CONNECT_TIMEOUT, reader.read_line(&mut line))
            .await
            .context("proxy header read timed out")??;
        if n == 0 {
            return Ok(());
        }
        total_hdr += n;
        if total_hdr > MAX_PROXY_HEADER_BYTES {
            write_http_error(reader.get_mut(), 431, "Request Header Fields Too Large").await;
            return Ok(());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.is_empty() {
            break;
        }
        header_lines.push(trimmed);
    }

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
}
