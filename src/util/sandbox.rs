//! Client for the hardened `vivy-sandboxd` runner daemon over its Unix domain socket.
//!
//! `vivy` itself never talks to Docker or gVisor; it sends validated requests and streams
//! input/output files to `vivy-sandboxd` over `/run/vivy-sandbox/sandbox.sock`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tracing::{Instrument as _, info_span};

pub use super::sandbox_proto::{
    DEFAULT_SOCKET_PATH, DEFAULT_TIMEOUT_SECS, DaemonRequest, DaemonResponse, HealthInfo, Language,
    MAX_INPUT_FILE_BYTES, MAX_OUTPUT_FILE_BYTES, MAX_PAGE_BYTES, MAX_PAGE_FILES, MAX_TIMEOUT_SECS,
    MAX_TOTAL_INPUT_BYTES, MAX_TOTAL_OUTPUT_BYTES, OutputFileMeta, RunRequest, RunResponse,
    StagedInput, TtsJob, WorkspaceAction, WorkspaceEntry, WorkspaceRequest, WorkspaceResponse,
    sanitize_page_slug, sanitize_rel_path, validate_workspace_id,
};

#[cfg(unix)]
use super::sandbox_proto::{read_frame, write_frame};

/// One input file to stream into `/work/inputs/<name>` before executing a sandbox run.
pub enum InputSource {
    Bytes { name: String, data: Vec<u8> },
    File { name: String, path: PathBuf },
}

/// One output file streamed back from `/work/out/<path>` after a sandbox run.
#[derive(Debug, Clone)]
pub struct FetchedFile {
    pub path: String,
    pub data: Vec<u8>,
}

/// Full result of a sandbox execution, including any requested output file payloads and
/// static page bundle files collected from `/work/out/page/`.
#[derive(Debug, Clone)]
pub struct RunResult {
    pub meta: RunResponse,
    pub files: Vec<FetchedFile>,
    pub page_files: Vec<FetchedFile>,
}

/// Canonical persistent sandbox workspace ID for a guild or DM (`guild_<id>` or `dm_<user>`).
pub fn workspace_id_for(guild: Option<u64>, user: u64) -> String {
    match guild {
        Some(g) => format!("guild_{g}"),
        None => format!("dm_{user}"),
    }
}

fn new_request_id() -> String {
    format!("{:016x}", fastrand::u64(..))
}

/// Thin async client for `vivy-sandboxd`.
#[derive(Debug, Clone)]
pub struct SandboxClient {
    socket_path: PathBuf,
}

impl SandboxClient {
    /// Reads `[features.sandbox].socket` from `config` (when set), else falls back to
    /// `VIVY_SANDBOX_SOCKET` / [`DEFAULT_SOCKET_PATH`]. Lets features like `voice` and
    /// `antigravity` share the configured sandbox socket without importing `features::sandbox`.
    pub fn from_bot_config(config: &crate::core::config::Config) -> Self {
        #[derive(Default, serde::Deserialize)]
        #[serde(default)]
        struct SandboxSocket {
            socket: Option<String>,
        }
        let socket = config
            .feature_part::<SandboxSocket>("sandbox")
            .ok()
            .and_then(|s| s.socket);
        Self::from_config(socket.as_deref())
    }

    /// Uses `override_path`, else `VIVY_SANDBOX_SOCKET` env var, else [`DEFAULT_SOCKET_PATH`].
    pub fn from_config(override_path: Option<&str>) -> Self {
        let path = override_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| super::env_key("VIVY_SANDBOX_SOCKET").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH));
        Self { socket_path: path }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns true if the sandbox daemon socket exists on disk.
    pub fn is_configured_and_present(&self) -> bool {
        self.socket_path.exists()
    }

    #[cfg(unix)]
    pub async fn health(&self) -> Result<HealthInfo> {
        let mut stream = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::UnixStream::connect(&self.socket_path),
        )
        .await
        .context("timed out connecting to vivy-sandboxd")?
        .with_context(|| {
            format!(
                "connecting to vivy-sandboxd at {}",
                self.socket_path.display()
            )
        })?;
        tokio::time::timeout(Duration::from_secs(5), async {
            write_frame(&mut stream, &DaemonRequest::Health).await?;
            stream.flush().await?;
            match read_frame::<_, DaemonResponse>(&mut stream).await? {
                DaemonResponse::Health(info) => Ok(info),
                DaemonResponse::Error { message } => bail!("sandbox daemon error: {message}"),
                other => bail!("unexpected sandbox daemon response: {other:?}"),
            }
        })
        .await
        .context("timed out waiting for vivy-sandboxd health response")?
    }

    #[cfg(not(unix))]
    pub async fn health(&self) -> Result<HealthInfo> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }

    #[cfg(unix)]
    pub async fn workspace(&self, mut req: WorkspaceRequest) -> Result<WorkspaceResponse> {
        validate_workspace_id(&req.workspace_id)?;
        let req_id = req.request_id.get_or_insert_with(new_request_id).clone();
        let span = info_span!("sandbox.workspace", %req_id, workspace_id = %req.workspace_id);
        async move {
            let mut stream = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::net::UnixStream::connect(&self.socket_path),
            )
            .await
            .context("timed out connecting to vivy-sandboxd")?
            .with_context(|| {
                format!(
                    "connecting to vivy-sandboxd at {}",
                    self.socket_path.display()
                )
            })?;
            tokio::time::timeout(Duration::from_secs(30), async {
                write_frame(&mut stream, &DaemonRequest::Workspace(req)).await?;
                stream.flush().await?;
                match read_frame::<_, DaemonResponse>(&mut stream).await? {
                    DaemonResponse::Workspace(resp) => Ok(resp),
                    DaemonResponse::Error { message } => bail!("{message}"),
                    other => bail!("unexpected sandbox daemon response: {other:?}"),
                }
            })
            .await
            .context("timed out waiting for vivy-sandboxd workspace response")?
        }
        .instrument(span)
        .await
    }

    #[cfg(not(unix))]
    pub async fn workspace(&self, _req: WorkspaceRequest) -> Result<WorkspaceResponse> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }

    /// Writes `data` to `/workspace/<rel_path>` inside `workspace_id` without spawning a container.
    #[cfg(unix)]
    pub async fn write_workspace_file(
        &self,
        workspace_id: &str,
        rel_path: &str,
        data: &[u8],
    ) -> Result<WorkspaceResponse> {
        validate_workspace_id(workspace_id)?;
        let clean = sanitize_rel_path(rel_path)?;
        let size = data.len() as u64;
        if size > MAX_INPUT_FILE_BYTES {
            bail!(
                "workspace file '{}' is too large ({size} bytes, max {MAX_INPUT_FILE_BYTES})",
                clean.display()
            );
        }
        let mut stream = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::UnixStream::connect(&self.socket_path),
        )
        .await
        .context("timed out connecting to vivy-sandboxd")?
        .with_context(|| {
            format!(
                "connecting to vivy-sandboxd at {}",
                self.socket_path.display()
            )
        })?;
        let req = WorkspaceRequest {
            workspace_id: workspace_id.to_string(),
            action: WorkspaceAction::Write {
                path: clean.to_string_lossy().into_owned(),
                size,
            },
            request_id: Some(new_request_id()),
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            write_frame(&mut stream, &DaemonRequest::Workspace(req)),
        )
        .await
        .context("timed out sending workspace write request to vivy-sandboxd")??;
        let write_res = tokio::time::timeout(Duration::from_secs(120), async {
            stream.write_all(data).await?;
            stream.flush().await
        })
        .await
        .context("timed out streaming workspace file bytes to vivy-sandboxd")?;
        if let Err(write_err) = write_res {
            // If the daemon rejected the request early (e.g. quota exceeded or workspace busy),
            // try reading its error frame before surfacing `BrokenPipe`.
            if let Ok(Ok(DaemonResponse::Error { message })) = tokio::time::timeout(
                Duration::from_secs(2),
                read_frame::<_, DaemonResponse>(&mut stream),
            )
            .await
            {
                bail!("{message}");
            }
            return Err(write_err).context("streaming workspace file bytes to vivy-sandboxd");
        }
        match tokio::time::timeout(
            Duration::from_secs(30),
            read_frame::<_, DaemonResponse>(&mut stream),
        )
        .await
        .context("timed out waiting for vivy-sandboxd workspace write response")??
        {
            DaemonResponse::Workspace(resp) => Ok(resp),
            DaemonResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected sandbox daemon response: {other:?}"),
        }
    }

    #[cfg(not(unix))]
    pub async fn write_workspace_file(
        &self,
        _workspace_id: &str,
        _rel_path: &str,
        _data: &[u8],
    ) -> Result<WorkspaceResponse> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }

    /// Reads raw bytes of `/workspace/<rel_path>` inside `workspace_id`, capped at `max_bytes`.
    #[cfg(unix)]
    pub async fn read_workspace_bytes(
        &self,
        workspace_id: &str,
        rel_path: &str,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        validate_workspace_id(workspace_id)?;
        let clean = sanitize_rel_path(rel_path)?;
        let cap = max_bytes.min(MAX_OUTPUT_FILE_BYTES);
        let mut stream = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::UnixStream::connect(&self.socket_path),
        )
        .await
        .context("timed out connecting to vivy-sandboxd")?
        .with_context(|| {
            format!(
                "connecting to vivy-sandboxd at {}",
                self.socket_path.display()
            )
        })?;
        let req = WorkspaceRequest {
            workspace_id: workspace_id.to_string(),
            action: WorkspaceAction::ReadBytes {
                path: clean.to_string_lossy().into_owned(),
                max_bytes: Some(cap),
            },
            request_id: Some(new_request_id()),
        };
        write_frame(&mut stream, &DaemonRequest::Workspace(req)).await?;
        stream.flush().await?;
        let resp = tokio::time::timeout(
            Duration::from_secs(30),
            read_frame::<_, DaemonResponse>(&mut stream),
        )
        .await
        .context("timed out waiting for vivy-sandboxd workspace read response")??;
        match resp {
            DaemonResponse::Workspace(meta) => {
                if meta.byte_size > cap {
                    bail!(
                        "workspace file '{}' exceeded max_bytes ({} > {cap})",
                        clean.display(),
                        meta.byte_size
                    );
                }
                let mut data = vec![0u8; meta.byte_size as usize];
                tokio::time::timeout(Duration::from_secs(60), stream.read_exact(&mut data))
                    .await
                    .context("timed out reading workspace file bytes")?
                    .with_context(|| format!("reading workspace file '{}'", clean.display()))?;
                Ok(data)
            }
            DaemonResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected sandbox daemon response: {other:?}"),
        }
    }

    #[cfg(not(unix))]
    pub async fn read_workspace_bytes(
        &self,
        _workspace_id: &str,
        _rel_path: &str,
        _max_bytes: u64,
    ) -> Result<Vec<u8>> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }

    #[cfg(unix)]
    pub async fn run(&self, mut req: RunRequest, inputs: Vec<InputSource>) -> Result<RunResult> {
        if let Some(ws) = &req.workspace_id {
            validate_workspace_id(ws)?;
        }
        let req_id = req.request_id.get_or_insert_with(new_request_id).clone();
        req.timeout_secs = req.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
        let span = info_span!(
            "sandbox.run",
            %req_id,
            user_id = %req.user_id,
            lang = req.language.as_str()
        );
        async move {
            // Validate and stat all staged inputs before opening the connection.
            let mut staged_meta = Vec::with_capacity(inputs.len());
            let mut total_in: u64 = 0;
            for src in &inputs {
                let (name, size) = match src {
                    InputSource::Bytes { name, data } => (name.as_str(), data.len() as u64),
                    InputSource::File { name, path } => {
                        let meta = tokio::fs::metadata(path)
                            .await
                            .with_context(|| format!("reading metadata for {}", path.display()))?;
                        (name.as_str(), meta.len())
                    }
                };
                let clean = sanitize_rel_path(name)?;
                if size > MAX_INPUT_FILE_BYTES {
                    bail!(
                        "input file '{}' is too large ({} bytes, max {})",
                        clean.display(),
                        size,
                        MAX_INPUT_FILE_BYTES
                    );
                }
                total_in = total_in.saturating_add(size);
                if total_in > MAX_TOTAL_INPUT_BYTES {
                    bail!("total input files exceed {} bytes", MAX_TOTAL_INPUT_BYTES);
                }
                staged_meta.push(StagedInput {
                    name: clean.to_string_lossy().into_owned(),
                    size,
                });
            }
            req.inputs = staged_meta;

            // Validate fetch_outputs paths too.
            for out in &mut req.fetch_outputs {
                let clean = sanitize_rel_path(out)?;
                *out = clean.to_string_lossy().into_owned();
            }

            let mut stream = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::net::UnixStream::connect(&self.socket_path),
            )
            .await
            .context("timed out connecting to vivy-sandboxd")?
            .with_context(|| {
                format!(
                    "connecting to vivy-sandboxd at {}",
                    self.socket_path.display()
                )
            })?;

            write_frame(&mut stream, &DaemonRequest::Run(req.clone())).await?;
            for src in inputs {
                match src {
                    InputSource::Bytes { data, .. } => {
                        stream
                            .write_all(&data)
                            .await
                            .context("streaming input bytes to vivy-sandboxd")?;
                    }
                    InputSource::File { path, .. } => {
                        let mut file = tokio::fs::File::open(&path)
                            .await
                            .with_context(|| format!("opening input {}", path.display()))?;
                        tokio::io::copy(&mut file, &mut stream)
                            .await
                            .with_context(|| {
                                format!("streaming {} to vivy-sandboxd", path.display())
                            })?;
                    }
                }
            }
            stream.flush().await?;

            // Give the daemon timeout + 30s grace for container teardown & output streaming.
            let read_timeout = Duration::from_secs(req.timeout_secs.saturating_add(30));
            let response = tokio::time::timeout(read_timeout, decode_run_response(&mut stream))
                .await
                .context("timed out waiting for vivy-sandboxd response")??;

            Ok(response)
        }
        .instrument(span)
        .await
    }

    #[cfg(not(unix))]
    pub async fn run(&self, _req: RunRequest, _inputs: Vec<InputSource>) -> Result<RunResult> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }

    /// Executes a trusted structured Kokoro-82M TTS job via `DaemonRequest::RunTts`.
    #[cfg(unix)]
    pub async fn run_tts(&self, mut job: TtsJob) -> Result<RunResult> {
        let clean_out = sanitize_rel_path(&job.output)?;
        job.output = clean_out.to_string_lossy().into_owned();
        job.timeout_secs = job.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);
        let req_id = job.request_id.get_or_insert_with(new_request_id).clone();
        let span = info_span!("sandbox.run_tts", %req_id, user_id = %job.user_id);
        async move {
            let mut stream = tokio::time::timeout(
                Duration::from_secs(10),
                tokio::net::UnixStream::connect(&self.socket_path),
            )
            .await
            .context("timed out connecting to vivy-sandboxd")?
            .with_context(|| {
                format!(
                    "connecting to vivy-sandboxd at {}",
                    self.socket_path.display()
                )
            })?;

            write_frame(&mut stream, &DaemonRequest::RunTts(job.clone())).await?;
            stream.flush().await?;

            let read_timeout = Duration::from_secs(job.timeout_secs.saturating_add(30));
            tokio::time::timeout(read_timeout, decode_run_response(&mut stream))
                .await
                .context("timed out waiting for vivy-sandboxd TTS response")?
        }
        .instrument(span)
        .await
    }

    #[cfg(not(unix))]
    pub async fn run_tts(&self, _job: TtsJob) -> Result<RunResult> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }
}

async fn decode_run_response<R: AsyncRead + Unpin>(stream: &mut R) -> Result<RunResult> {
    let resp = read_frame::<_, DaemonResponse>(stream).await?;
    match resp {
        DaemonResponse::Run(meta) => {
            let files = read_fetched_batch(
                stream,
                &meta.fetched_files,
                usize::MAX,
                MAX_OUTPUT_FILE_BYTES,
                MAX_TOTAL_OUTPUT_BYTES,
                "sandbox output",
            )
            .await?;
            let page_files = read_fetched_batch(
                stream,
                &meta.page_files,
                MAX_PAGE_FILES,
                MAX_PAGE_BYTES,
                MAX_PAGE_BYTES,
                "sandbox page file",
            )
            .await?;
            Ok(RunResult {
                meta,
                files,
                page_files,
            })
        }
        DaemonResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected sandbox daemon response: {other:?}"),
    }
}

async fn read_fetched_batch<R: AsyncRead + Unpin>(
    stream: &mut R,
    metas: &[OutputFileMeta],
    max_files: usize,
    max_single: u64,
    max_total: u64,
    label: &str,
) -> Result<Vec<FetchedFile>> {
    if metas.len() > max_files {
        bail!(
            "{label} count ({}) exceeds limit ({max_files})",
            metas.len()
        );
    }
    let mut total: u64 = 0;
    let mut files = Vec::with_capacity(metas.len());
    for f in metas {
        let clean = sanitize_rel_path(&f.path)
            .with_context(|| format!("invalid {label} path {:?}", f.path))?;
        if f.size > max_single {
            bail!("{label} '{}' exceeded size limit", f.path);
        }
        total = total.saturating_add(f.size);
        if total > max_total {
            bail!("{label}s exceeded total size limit");
        }
        let mut data = vec![0u8; f.size as usize];
        stream
            .read_exact(&mut data)
            .await
            .with_context(|| format!("reading {label} '{}'", f.path))?;
        files.push(FetchedFile {
            path: clean.to_string_lossy().into_owned(),
            data,
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[tokio::test]
    async fn decode_run_response_streams_fetched_and_page_files() {
        let mut wire = Vec::new();
        let meta = RunResponse {
            exit_code: 0,
            timed_out: false,
            duration_ms: 42,
            stdout: "ok".into(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            output_files: vec![
                OutputFileMeta {
                    path: "chart.png".into(),
                    size: 3,
                },
                OutputFileMeta {
                    path: "page/index.html".into(),
                    size: 9,
                },
            ],
            fetched_files: vec![OutputFileMeta {
                path: "chart.png".into(),
                size: 3,
            }],
            page_files: vec![
                OutputFileMeta {
                    path: "index.html".into(),
                    size: 9,
                },
                OutputFileMeta {
                    path: "img/plot.png".into(),
                    size: 4,
                },
            ],
            network_hosts: Vec::new(),
            blocked_requests: 0,
            network_bytes: 0,
        };
        write_frame(&mut wire, &DaemonResponse::Run(meta))
            .await
            .unwrap();
        wire.extend_from_slice(b"PNG");
        wire.extend_from_slice(b"<h1>h</h1>"[..9].as_ref());
        wire.extend_from_slice(b"PLOT");

        let mut cursor = Cursor::new(wire);
        let decoded = decode_run_response(&mut cursor).await.unwrap();
        assert_eq!(decoded.files.len(), 1);
        assert_eq!(decoded.files[0].path, "chart.png");
        assert_eq!(decoded.files[0].data, b"PNG");
        assert_eq!(decoded.page_files.len(), 2);
        assert_eq!(decoded.page_files[0].path, "index.html");
        assert_eq!(decoded.page_files[1].path, "img/plot.png");
        assert_eq!(decoded.page_files[1].data, b"PLOT");
    }

    #[tokio::test]
    async fn read_fetched_batch_enforces_page_limits_and_path_sanitization() {
        let metas: Vec<OutputFileMeta> = (0..=MAX_PAGE_FILES)
            .map(|i| OutputFileMeta {
                path: format!("f{i}.txt"),
                size: 1,
            })
            .collect();
        let data = vec![b'a'; metas.len()];
        let mut cursor = Cursor::new(data);
        let err = read_fetched_batch(
            &mut cursor,
            &metas,
            MAX_PAGE_FILES,
            MAX_PAGE_BYTES,
            MAX_PAGE_BYTES,
            "sandbox page file",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("count"), "{err}");

        let bad = vec![OutputFileMeta {
            path: "../escape.html".into(),
            size: 2,
        }];
        let mut cursor = Cursor::new(b"hi".to_vec());
        let err = read_fetched_batch(
            &mut cursor,
            &bad,
            MAX_PAGE_FILES,
            MAX_PAGE_BYTES,
            MAX_PAGE_BYTES,
            "sandbox page file",
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid sandbox page file path"));
    }
}
