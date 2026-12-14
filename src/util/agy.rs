//! Async Unix-socket client for `vivy-agyd` (the isolated owner-only Antigravity CLI daemon).
//!
//! `vivy` itself never spawns `agy` or holds Antigravity OAuth credentials; it talks to
//! `vivy-agyd` over `/run/vivy-agy/agy.sock` (mode `0660`, `vivy-agy:vivy`).

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

pub use super::agy_proto::{
    AgyRunRequest, AgyRunResponse, DEFAULT_SOCKET_PATH, DEFAULT_TIMEOUT_SECS, DaemonRequest,
    DaemonResponse, FileMeta, HealthInfo, MAX_INPUT_FILE_BYTES, MAX_OUTPUT_FILE_BYTES,
    MAX_OUTPUT_FILES, MAX_PAGE_BYTES, MAX_TIMEOUT_SECS, MAX_TOTAL_INPUT_BYTES,
    MAX_TOTAL_OUTPUT_BYTES, MIN_TIMEOUT_SECS, sanitize_rel_path, validate_conversation_id,
    validate_effort,
};

#[cfg(unix)]
use super::agy_proto::{read_frame, write_frame};

/// One input file streamed into `<job>/inputs/<name>` before executing `agy`.
#[derive(Debug, Clone)]
pub struct StagedInput {
    pub name: String,
    pub data: Vec<u8>,
}

/// One output or page file streamed back from `vivy-agyd`.
#[derive(Debug, Clone)]
pub struct ReturnedFile {
    pub path: String,
    pub data: Vec<u8>,
}

/// Complete result of an Antigravity task run.
#[derive(Debug, Clone)]
pub struct AgyRunResult {
    pub meta: AgyRunResponse,
    pub output_files: Vec<ReturnedFile>,
    pub page_files: Vec<ReturnedFile>,
}

/// Thin async client for `vivy-agyd`.
#[derive(Debug, Clone)]
pub struct AgyClient {
    socket_path: PathBuf,
}

impl AgyClient {
    /// Uses `override_path`, else `VIVY_AGY_SOCKET` env var, else [`DEFAULT_SOCKET_PATH`].
    pub fn from_config(override_path: Option<&str>) -> Self {
        let path = override_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| super::env_key("VIVY_AGY_SOCKET").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH));
        Self { socket_path: path }
    }

    #[cfg(unix)]
    pub async fn health(&self) -> Result<HealthInfo> {
        let mut stream = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::UnixStream::connect(&self.socket_path),
        )
        .await
        .context("timed out connecting to vivy-agyd")?
        .with_context(|| format!("connecting to vivy-agyd at {}", self.socket_path.display()))?;
        write_frame(&mut stream, &DaemonRequest::Health).await?;
        stream.flush().await?;
        match tokio::time::timeout(
            Duration::from_secs(10),
            read_frame::<_, DaemonResponse>(&mut stream),
        )
        .await
        .context("timed out waiting for vivy-agyd health")??
        {
            DaemonResponse::Health(info) => Ok(info),
            DaemonResponse::Error { message } => bail!("antigravity daemon error: {message}"),
            other => bail!("unexpected antigravity daemon response: {other:?}"),
        }
    }

    #[cfg(not(unix))]
    pub async fn health(&self) -> Result<HealthInfo> {
        bail!("vivy-agyd is only supported on Unix hosts")
    }

    #[cfg(unix)]
    pub async fn run(
        &self,
        mut req: AgyRunRequest,
        inputs: &[StagedInput],
    ) -> Result<AgyRunResult> {
        req.timeout_secs = req.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);
        if let Some(id) = req.resume_conversation_id.as_deref() {
            validate_conversation_id(id)?;
        }
        if let Some(effort) = req.effort.as_deref() {
            validate_effort(effort)?;
        }

        let mut total_in: u64 = 0;
        req.inputs = Vec::with_capacity(inputs.len());
        for inp in inputs {
            let rel = sanitize_rel_path(&inp.name)?;
            let size = inp.data.len() as u64;
            if size > MAX_INPUT_FILE_BYTES {
                bail!(
                    "staged input '{}' exceeds {} MiB limit",
                    inp.name,
                    MAX_INPUT_FILE_BYTES / (1024 * 1024)
                );
            }
            total_in = total_in.saturating_add(size);
            if total_in > MAX_TOTAL_INPUT_BYTES {
                bail!("total staged inputs exceed limit");
            }
            req.inputs.push(FileMeta {
                path: rel.to_string_lossy().into_owned(),
                size,
            });
        }

        let mut stream = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::UnixStream::connect(&self.socket_path),
        )
        .await
        .context("timed out connecting to vivy-agyd")?
        .with_context(|| format!("connecting to vivy-agyd at {}", self.socket_path.display()))?;

        let wait_timeout = Duration::from_secs(req.timeout_secs + 45);
        write_frame(&mut stream, &DaemonRequest::Run(req)).await?;
        for inp in inputs {
            stream
                .write_all(&inp.data)
                .await
                .with_context(|| format!("streaming input '{}'", inp.name))?;
        }
        stream.flush().await?;

        let meta =
            match tokio::time::timeout(wait_timeout, read_frame::<_, DaemonResponse>(&mut stream))
                .await
                .context("timed out waiting for vivy-agyd response")??
            {
                DaemonResponse::Run(resp) => resp,
                DaemonResponse::Error { message } => bail!("{message}"),
                other => bail!("unexpected antigravity daemon response: {other:?}"),
            };

        let output_files = read_file_batch(
            &mut stream,
            &meta.output_files,
            MAX_OUTPUT_FILE_BYTES,
            MAX_TOTAL_OUTPUT_BYTES,
        )
        .await?;
        let page_files = read_file_batch(
            &mut stream,
            &meta.page_files,
            MAX_PAGE_BYTES,
            MAX_PAGE_BYTES,
        )
        .await?;

        Ok(AgyRunResult {
            meta,
            output_files,
            page_files,
        })
    }

    #[cfg(not(unix))]
    pub async fn run(&self, _req: AgyRunRequest, _inputs: &[StagedInput]) -> Result<AgyRunResult> {
        bail!("vivy-agyd is only supported on Unix hosts")
    }
}

#[cfg(unix)]
async fn read_file_batch(
    stream: &mut tokio::net::UnixStream,
    metas: &[FileMeta],
    max_single: u64,
    max_total: u64,
) -> Result<Vec<ReturnedFile>> {
    let mut total: u64 = 0;
    let mut files = Vec::with_capacity(metas.len());
    for f in metas {
        if f.size > max_single {
            bail!("returned file '{}' exceeds size limit", f.path);
        }
        total = total.saturating_add(f.size);
        if total > max_total {
            bail!("returned files exceed total size limit");
        }
        let mut buf = vec![0u8; f.size as usize];
        stream
            .read_exact(&mut buf)
            .await
            .with_context(|| format!("reading returned file '{}'", f.path))?;
        files.push(ReturnedFile {
            path: f.path.clone(),
            data: buf,
        });
    }
    Ok(files)
}
