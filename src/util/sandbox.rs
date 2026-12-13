//! Client for the hardened `vivy-sandboxd` runner daemon over its Unix domain socket.
//!
//! `vivy` itself never talks to Docker or gVisor; it sends validated requests and streams
//! input/output files to `vivy-sandboxd` over `/run/vivy-sandbox/sandbox.sock`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

pub use super::sandbox_proto::{
    DEFAULT_SOCKET_PATH, DEFAULT_TIMEOUT_SECS, DaemonRequest, DaemonResponse, HealthInfo, Language,
    MAX_INPUT_FILE_BYTES, MAX_OUTPUT_FILE_BYTES, MAX_TIMEOUT_SECS, MAX_TOTAL_INPUT_BYTES,
    MAX_TOTAL_OUTPUT_BYTES, RunRequest, RunResponse, StagedInput, WorkspaceAction,
    WorkspaceRequest, WorkspaceResponse, sanitize_page_slug, sanitize_rel_path,
    validate_workspace_id,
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

/// Full result of a sandbox execution, including any requested output file payloads.
#[derive(Debug, Clone)]
pub struct RunResult {
    pub meta: RunResponse,
    pub files: Vec<FetchedFile>,
}

/// Thin async client for `vivy-sandboxd`.
#[derive(Debug, Clone)]
pub struct SandboxClient {
    socket_path: PathBuf,
}

impl SandboxClient {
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
        write_frame(&mut stream, &DaemonRequest::Health).await?;
        stream.flush().await?;
        match read_frame::<_, DaemonResponse>(&mut stream).await? {
            DaemonResponse::Health(info) => Ok(info),
            DaemonResponse::Error { message } => bail!("sandbox daemon error: {message}"),
            other => bail!("unexpected sandbox daemon response: {other:?}"),
        }
    }

    #[cfg(not(unix))]
    pub async fn health(&self) -> Result<HealthInfo> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }

    #[cfg(unix)]
    pub async fn workspace(&self, req: WorkspaceRequest) -> Result<WorkspaceResponse> {
        validate_workspace_id(&req.workspace_id)?;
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
        write_frame(&mut stream, &DaemonRequest::Workspace(req)).await?;
        stream.flush().await?;
        match read_frame::<_, DaemonResponse>(&mut stream).await? {
            DaemonResponse::Workspace(resp) => Ok(resp),
            DaemonResponse::Error { message } => bail!("{message}"),
            other => bail!("unexpected sandbox daemon response: {other:?}"),
        }
    }

    #[cfg(not(unix))]
    pub async fn workspace(&self, _req: WorkspaceRequest) -> Result<WorkspaceResponse> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }

    #[cfg(unix)]
    pub async fn run(&self, mut req: RunRequest, inputs: Vec<InputSource>) -> Result<RunResult> {
        if let Some(ws) = &req.workspace_id {
            validate_workspace_id(ws)?;
        }
        req.timeout_secs = req.timeout_secs.clamp(1, MAX_TIMEOUT_SECS);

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
        let response = tokio::time::timeout(read_timeout, async {
            let resp = read_frame::<_, DaemonResponse>(&mut stream).await?;
            match resp {
                DaemonResponse::Run(meta) => {
                    let mut total_out: u64 = 0;
                    let mut files = Vec::with_capacity(meta.fetched_files.len());
                    for f in &meta.fetched_files {
                        if f.size > MAX_OUTPUT_FILE_BYTES {
                            bail!("sandbox output '{}' exceeded size limit", f.path);
                        }
                        total_out = total_out.saturating_add(f.size);
                        if total_out > MAX_TOTAL_OUTPUT_BYTES {
                            bail!("sandbox outputs exceeded total size limit");
                        }
                        let mut data = vec![0u8; f.size as usize];
                        stream
                            .read_exact(&mut data)
                            .await
                            .with_context(|| format!("reading sandbox output '{}'", f.path))?;
                        files.push(FetchedFile {
                            path: f.path.clone(),
                            data,
                        });
                    }
                    Ok(RunResult { meta, files })
                }
                DaemonResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected sandbox daemon response: {other:?}"),
            }
        })
        .await
        .context("timed out waiting for vivy-sandboxd response")??;

        Ok(response)
    }

    #[cfg(not(unix))]
    pub async fn run(&self, _req: RunRequest, _inputs: Vec<InputSource>) -> Result<RunResult> {
        bail!("vivy-sandboxd is only supported on Unix hosts")
    }
}
