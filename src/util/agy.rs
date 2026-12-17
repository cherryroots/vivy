//! Async client for `vivy-agyd` (the isolated owner-only Antigravity CLI daemon).
//!
//! Supports two transports:
//! - **HTTP + Bearer token over Tailscale** (`url = "http://100.x.y.z:8766"` + `VIVY_AGY_TOKEN`
//!   in `.env`), for talking to an isolated Linux VM on the owner's PC.
//! - **Local Unix domain socket** (`/run/vivy-agy/agy.sock`), when `vivy-agyd` runs on the same
//!   host as `vivy`.

use std::io::Cursor;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tracing::{Instrument as _, info_span};

pub use super::agy_proto::{
    AgyRunRequest, AgyRunResponse, DEFAULT_SOCKET_PATH, DEFAULT_TIMEOUT_SECS, DaemonRequest,
    DaemonResponse, FileMeta, HealthInfo, MAX_INPUT_FILE_BYTES, MAX_OUTPUT_FILE_BYTES,
    MAX_OUTPUT_FILES, MAX_PAGE_BYTES, MAX_PAGE_FILES, MAX_TIMEOUT_SECS, MAX_TOTAL_INPUT_BYTES,
    MAX_TOTAL_OUTPUT_BYTES, MIN_TIMEOUT_SECS, read_frame, sanitize_rel_path,
    validate_conversation_id, validate_effort, write_frame,
};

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

#[derive(Debug, Clone)]
enum Transport {
    Unix(PathBuf),
    Http { base_url: String, token: String },
}

fn new_request_id() -> String {
    format!("{:016x}", fastrand::u64(..))
}

/// Thin async client for `vivy-agyd`.
#[derive(Debug, Clone)]
pub struct AgyClient {
    transport: Transport,
}

impl AgyClient {
    /// Picks HTTP when `url_override` or `VIVY_AGY_URL` is set (authenticated via
    /// `VIVY_AGY_TOKEN`), otherwise connects to `socket_override`, `VIVY_AGY_SOCKET`, or
    /// [`DEFAULT_SOCKET_PATH`].
    pub fn from_config(url_override: Option<&str>, socket_override: Option<&str>) -> Self {
        let url = url_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| super::env_key("VIVY_AGY_URL"));
        if let Some(base) = url {
            let token = super::env_key("VIVY_AGY_TOKEN").unwrap_or_default();
            return Self {
                transport: Transport::Http {
                    base_url: base.trim_end_matches('/').to_string(),
                    token,
                },
            };
        }
        let path = socket_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| super::env_key("VIVY_AGY_SOCKET").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH));
        Self {
            transport: Transport::Unix(path),
        }
    }

    pub async fn health(&self) -> Result<HealthInfo> {
        match &self.transport {
            Transport::Http { base_url, token } => {
                if token.trim().is_empty() {
                    bail!("VIVY_AGY_TOKEN is not set in .env");
                }
                let resp = super::http::internal_client()
                    .get(format!("{base_url}/health"))
                    .timeout(Duration::from_secs(5))
                    .bearer_auth(token)
                    .send()
                    .await
                    .with_context(|| format!("reaching vivy-agyd at {base_url}"))?;
                let status = resp.status();
                if !status.is_success() {
                    let body = resp.text().await.unwrap_or_default();
                    bail!("vivy-agyd health returned {status}: {}", body.trim());
                }
                resp.json::<HealthInfo>()
                    .await
                    .context("decoding vivy-agyd health response")
            }
            Transport::Unix(socket_path) => health_unix(socket_path).await,
        }
    }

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

        let req_id = req.request_id.get_or_insert_with(new_request_id).clone();
        let span = info_span!("agy.run", %req_id);
        match &self.transport {
            Transport::Http { base_url, token } => {
                run_http(base_url, token, req, inputs, &req_id)
                    .instrument(span)
                    .await
            }
            Transport::Unix(socket_path) => {
                run_unix(socket_path, req, inputs).instrument(span).await
            }
        }
    }
}

async fn run_http(
    base_url: &str,
    token: &str,
    req: AgyRunRequest,
    inputs: &[StagedInput],
    req_id: &str,
) -> Result<AgyRunResult> {
    if token.trim().is_empty() {
        bail!("VIVY_AGY_TOKEN is not set in .env");
    }
    let wait_timeout = Duration::from_secs(req.timeout_secs + 45);
    let mut body = Vec::new();
    write_frame(&mut body, &DaemonRequest::Run(req)).await?;
    for inp in inputs {
        body.extend_from_slice(&inp.data);
    }

    let resp = super::http::internal_client()
        .post(format!("{base_url}/run"))
        .timeout(wait_timeout)
        .bearer_auth(token)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header("X-Request-Id", req_id)
        .body(body)
        .send()
        .await
        .with_context(|| format!("calling vivy-agyd at {base_url}/run"))?;

    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .context("reading vivy-agyd response body")?;
    if !status.is_success() {
        let msg = String::from_utf8_lossy(&bytes);
        bail!("vivy-agyd returned {status}: {}", msg.trim());
    }

    let mut cursor = Cursor::new(bytes.as_ref());
    decode_run_response(&mut cursor).await
}

#[cfg(unix)]
async fn health_unix(socket_path: &std::path::Path) -> Result<HealthInfo> {
    let mut stream = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::UnixStream::connect(socket_path),
    )
    .await
    .context("timed out connecting to vivy-agyd")?
    .with_context(|| format!("connecting to vivy-agyd at {}", socket_path.display()))?;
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
async fn health_unix(_socket_path: &std::path::Path) -> Result<HealthInfo> {
    bail!("Unix sockets are only supported on Unix hosts; configure `url` for HTTP")
}

#[cfg(unix)]
async fn run_unix(
    socket_path: &std::path::Path,
    req: AgyRunRequest,
    inputs: &[StagedInput],
) -> Result<AgyRunResult> {
    let mut stream = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::UnixStream::connect(socket_path),
    )
    .await
    .context("timed out connecting to vivy-agyd")?
    .with_context(|| format!("connecting to vivy-agyd at {}", socket_path.display()))?;

    let wait_timeout = Duration::from_secs(req.timeout_secs + 45);
    write_frame(&mut stream, &DaemonRequest::Run(req)).await?;
    for inp in inputs {
        stream
            .write_all(&inp.data)
            .await
            .with_context(|| format!("streaming input '{}'", inp.name))?;
    }
    stream.flush().await?;

    tokio::time::timeout(wait_timeout, decode_run_response(&mut stream))
        .await
        .context("timed out waiting for vivy-agyd response")?
}

#[cfg(not(unix))]
async fn run_unix(
    _socket_path: &std::path::Path,
    _req: AgyRunRequest,
    _inputs: &[StagedInput],
) -> Result<AgyRunResult> {
    bail!("Unix sockets are only supported on Unix hosts; configure `url` for HTTP")
}

async fn decode_run_response<R: AsyncRead + Unpin>(reader: &mut R) -> Result<AgyRunResult> {
    let meta = match read_frame::<_, DaemonResponse>(reader).await? {
        DaemonResponse::Run(resp) => resp,
        DaemonResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected antigravity daemon response: {other:?}"),
    };
    let output_files = read_file_batch(
        reader,
        &meta.output_files,
        MAX_OUTPUT_FILES,
        MAX_OUTPUT_FILE_BYTES,
        MAX_TOTAL_OUTPUT_BYTES,
    )
    .await?;
    let page_files = read_file_batch(
        reader,
        &meta.page_files,
        MAX_PAGE_FILES,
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

async fn read_file_batch<R: AsyncRead + Unpin>(
    reader: &mut R,
    metas: &[FileMeta],
    max_files: usize,
    max_single: u64,
    max_total: u64,
) -> Result<Vec<ReturnedFile>> {
    if metas.len() > max_files {
        bail!(
            "returned file count ({}) exceeds limit ({max_files})",
            metas.len()
        );
    }
    let mut total: u64 = 0;
    let mut files = Vec::with_capacity(metas.len());
    for f in metas {
        let clean = sanitize_rel_path(&f.path)
            .with_context(|| format!("invalid returned file path {:?}", f.path))?;
        if f.size > max_single {
            bail!("returned file '{}' exceeds size limit", f.path);
        }
        total = total.saturating_add(f.size);
        if total > max_total {
            bail!("returned files exceed total size limit");
        }
        let mut buf = vec![0u8; f.size as usize];
        reader
            .read_exact(&mut buf)
            .await
            .with_context(|| format!("reading returned file '{}'", f.path))?;
        files.push(ReturnedFile {
            path: clean.to_string_lossy().into_owned(),
            data: buf,
        });
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_file_batch_enforces_count_and_sanitizes_paths() {
        let metas: Vec<FileMeta> = (0..=MAX_OUTPUT_FILES)
            .map(|i| FileMeta {
                path: format!("f{i}.txt"),
                size: 1,
            })
            .collect();
        let data = vec![b'x'; metas.len()];
        let mut cursor = Cursor::new(data.as_slice());
        let err = read_file_batch(
            &mut cursor,
            &metas,
            MAX_OUTPUT_FILES,
            MAX_OUTPUT_FILE_BYTES,
            MAX_TOTAL_OUTPUT_BYTES,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("file count"), "{err}");

        for bad_path in ["../escape.txt", "/etc/passwd", "a\\b.txt", ""] {
            let metas = vec![FileMeta {
                path: bad_path.to_string(),
                size: 2,
            }];
            let mut cursor = Cursor::new(b"hi".as_slice());
            let err = read_file_batch(
                &mut cursor,
                &metas,
                MAX_PAGE_FILES,
                MAX_PAGE_BYTES,
                MAX_PAGE_BYTES,
            )
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("invalid returned file path"),
                "expected invalid path error for {bad_path:?}, got: {err}"
            );
        }

        let metas = vec![FileMeta {
            path: "./sub/report.png".to_string(),
            size: 3,
        }];
        let mut cursor = Cursor::new(b"png".as_slice());
        let files = read_file_batch(
            &mut cursor,
            &metas,
            MAX_OUTPUT_FILES,
            MAX_OUTPUT_FILE_BYTES,
            MAX_TOTAL_OUTPUT_BYTES,
        )
        .await
        .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "sub/report.png");
        assert_eq!(files[0].data, b"png");
    }
}
