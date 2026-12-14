//! Hardened gVisor Linux sandbox workspace and interactive static page publishing.
//!
//! Exposes three chat tools:
//! - `sandbox_run`: execute Python, Bash, or Node.js inside an isolated gVisor container
//!   managed by `vivy-sandboxd` (offline by default; opt-in SSRF-proxied HTTP/HTTPS).
//! - `sandbox_workspace`: fast host-side list/read/delete/quota inspection of persistent
//!   `/workspace` files without spawning a container.
//! - `publish_page`: publish self-contained interactive HTML/CSS/JS pages (with locally
//!   vendored libraries under `/vendor/`) to Caddy on `pages.kirei.moe`.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Context as _;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{ReplyFile, ToolDef, ToolReply};
use crate::core::{Asker, BotCtx, Feature, Result, Stat, user_error};
use crate::util::discord::{MessageId, get_message};
use crate::util::media::{self, ModelImage};
use crate::util::pages::{
    self, DEFAULT_MAX_PAGE_BYTES, DEFAULT_PAGE_TTL_DAYS, DEFAULT_PAGES_BASE_URL, DEFAULT_PAGES_DIR,
    PageCaller, PageFile, PageStore,
};
use crate::util::sandbox::{
    DEFAULT_TIMEOUT_SECS, InputSource, Language, MAX_TIMEOUT_SECS, RunRequest, SandboxClient,
    WorkspaceAction, WorkspaceRequest, sanitize_rel_path,
};

const TOOL_RUN: &str = "sandbox_run";
const TOOL_WORKSPACE: &str = "sandbox_workspace";
const TOOL_PUBLISH_PAGE: &str = "publish_page";

/// Maximum Discord attachments pulled into `/work/inputs/` in one `sandbox_run`.
const MAX_STAGED_ATTACHMENTS: usize = 8;
/// Default cap per downloaded Discord attachment (100 MiB).
const DEFAULT_MAX_INPUT_BYTES: usize = 100 * 1024 * 1024;
/// Cumulative download cap across staged Discord attachments in one call (250 MiB).
const MAX_TOTAL_DOWNLOAD_BYTES: usize = 250 * 1024 * 1024;
/// Maximum output files attached to a single Discord reply.
const MAX_SEND_FILES: usize = 4;
/// Maximum images returned for visual inspection by the model in one call.
const MAX_INSPECT_IMAGES: usize = 4;
/// Maximum size per image passed back to the model via `inspect_images` (15 MiB).
const MAX_INSPECT_IMAGE_BYTES: usize = 15 * 1024 * 1024;
/// Maximum stdout/stderr characters shown back to the model.
const MAX_OUTPUT_CHARS: usize = 16_000;

/// `[features.sandbox]` settings in `config.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Override path to `vivy-sandboxd` Unix socket (default `/run/vivy-sandbox/sandbox.sock`).
    pub socket: Option<String>,
    /// Default execution timeout in seconds (1–180).
    pub timeout_secs: u64,
    /// Maximum size of a single Discord attachment downloaded into `/work/inputs/`.
    pub max_input_bytes: usize,
    /// Root directory served by Caddy for `publish_page` (default `/var/www/vivy-pages`).
    pub pages_dir: String,
    /// Public base URL of published pages (default `https://pages.kirei.moe`).
    pub pages_base_url: String,
    /// Unpinned published page lifetime in days (default `30`).
    pub page_ttl_days: u64,
    /// Maximum total bytes for one published page (default `10 MiB`).
    pub max_page_bytes: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            socket: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            pages_dir: DEFAULT_PAGES_DIR.to_string(),
            pages_base_url: DEFAULT_PAGES_BASE_URL.to_string(),
            page_ttl_days: DEFAULT_PAGE_TTL_DAYS,
            max_page_bytes: DEFAULT_MAX_PAGE_BYTES,
        }
    }
}

impl Settings {
    fn client(&self) -> SandboxClient {
        SandboxClient::from_config(self.socket.as_deref())
    }

    fn page_store(&self) -> PageStore {
        PageStore::new(
            &self.pages_dir,
            &self.pages_base_url,
            self.page_ttl_days,
            self.max_page_bytes,
        )
    }
}

pub struct Sandbox;

#[async_trait]
impl Feature for Sandbox {
    fn name(&self) -> &'static str {
        "sandbox"
    }

    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        let settings: Settings = ctx.config.feature("sandbox")?;
        let store = settings.page_store();
        pages::spawn_cleanup(&ctx.tasks, ctx.shutdown.clone(), store);
        Ok(())
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let settings: Settings = ctx.config.feature("sandbox")?;
        let client = settings.client();
        let value = match client.health().await {
            Ok(info) => format!(
                "{} ({}/{})",
                info.runtime, info.active_jobs, info.max_concurrent
            ),
            Err(_) => "offline".to_string(),
        };
        Ok(vec![Stat {
            name: "Sandbox".to_string(),
            value,
        }])
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: TOOL_RUN,
                description: "Run Python, Bash, or Node.js inside a hardened gVisor Linux sandbox for data analysis, \
charts, PDFs, Office files, video/audio/image editing (`ffmpeg`, ImageMagick, Pillow), web scraping/screenshots, \
and persistent server scripts. Runs in an ephemeral `/work` dir (put output files in `/work/out/`; staged Discord \
attachments appear in `/work/inputs/`); persistent server files live at `/workspace` (4 GiB quota). \
Preinstalled: `numpy`, `pandas`, `duckdb`, `scipy`, `matplotlib`, `seaborn`, `pillow`, `openpyxl`, `pypdf`, \
`pymupdf` (`fitz`), `pdfplumber`, `python-docx`, `python-pptx`, `qrcode`, `beautifulsoup4`, `lxml`, `httpx`, \
`requests`, `sympy`, `cairosvg`, `typst`, `yt-dlp`, `ffmpeg`, ImageMagick, `sox`, `graphviz`, `pandoc`, \
`sqlite3`, `jq`, `rg`, `node`, and Playwright Chromium via \
`import vivy_browse; vivy_browse.fetch_text(url, screenshot='/work/out/shot.png')` (or `vivy_browse.open_page(url)`). \
Offline by default; pass `network: true` only when fetching public web data/APIs/pages (SSRF-filtered proxy). \
Pass `send_files` to attach `/work/out/...` files to Discord, and `inspect_images` to view generated PNG/JPG/WebP images yourself before answering.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "language": {
                            "type": "string",
                            "enum": ["python", "bash", "node"],
                            "description": "Interpreter to execute `code` with (default: 'python')."
                        },
                        "code": {
                            "type": "string",
                            "description": "Script or command body to run inside `/work`."
                        },
                        "network": {
                            "type": "boolean",
                            "description": "Enable SSRF-proxied public HTTP/HTTPS access (default: false / offline)."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "description": "Wall-clock timeout in seconds (1–180, default: 60)."
                        },
                        "include_attachments": {
                            "type": "boolean",
                            "description": "If true, download attachments from the asker's message (and its replied-to message) into `/work/inputs/` before running."
                        },
                        "message_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional Discord message IDs in this channel whose attachments should be staged into `/work/inputs/`."
                        },
                        "send_files": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Relative paths under `/work/out/` (up to 4 files, within the server's Discord upload limit: 20 MiB default / 50 MiB Tier 2 / 100 MiB Tier 3) to attach to your Discord reply."
                        },
                        "inspect_images": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Relative paths under `/work/out/` (up to 4 PNG/JPG/WebP/GIF images) returned visually to you so you can inspect charts or screenshots."
                        }
                    },
                    "required": ["code"]
                }),
            },
            ToolDef {
                name: TOOL_WORKSPACE,
                description: "Inspect or clean up this server's persistent `/workspace` directory (4 GiB quota) without spawning a container: list files, read a UTF-8 text file, delete a file/folder, or check disk usage.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["list", "read", "delete", "usage"],
                            "description": "Operation to perform (default: 'list')."
                        },
                        "path": {
                            "type": "string",
                            "description": "Relative path inside `/workspace` (required for 'read' and 'delete'; optional subfolder for 'list')."
                        }
                    }
                }),
            },
            ToolDef {
                name: TOOL_PUBLISH_PAGE,
                description: "Publish or update an interactive static web page/app (HTML/CSS/JS/SVG/JSON) at a live URL so server members can click and use it. \
Pages run in a strict opaque-origin sandbox (`connect-src 'none'`, no external CDNs, noindex) and expire after 30 days unless pinned. \
Use `action: 'update'` with an existing `id` to overwrite a page in-place at its same permanent URL (great for scheduled dashboard refreshes). \
Also supports listing, deleting, pinning, or unpinning this server's published pages. \
Locally vendored libraries available under `/vendor/` (NO external CDNs allowed): \
`/vendor/chart.umd.min.js` (Chart.js 4), `/vendor/d3.min.js` (D3.js 7), `/vendor/three.min.js` (Three.js), \
`/vendor/mermaid.min.js` (Mermaid), `/vendor/Sortable.min.js` (SortableJS drag-and-drop), \
`/vendor/tabulator.min.js` & `/vendor/tabulator_midnight.min.css` (Tabulator interactive tables), \
`/vendor/highlight.min.js` & `/vendor/highlight-dark.min.css` (Highlight.js), `/vendor/matter.min.js` (Matter.js 2D physics), \
`/vendor/panzoom.min.js` (Panzoom), `/vendor/confetti.browser.min.js` (canvas-confetti), \
`/vendor/marked.min.js` (Marked), `/vendor/katex.min.css` & `/vendor/katex.min.js` (KaTeX), \
`/vendor/pico.min.css` (Pico CSS).",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["publish", "update", "list", "delete", "pin", "unpin"],
                            "description": "Operation to perform (default: 'publish'). Use 'update' with `id` to overwrite an existing page at its same URL."
                        },
                        "title": {
                            "type": "string",
                            "description": "Short human-readable page title (required for 'publish'; optional rename for 'update')."
                        },
                        "slug": {
                            "type": "string",
                            "description": "Optional short URL slug prefix (lowercase letters/numbers/hyphens)."
                        },
                        "html": {
                            "type": "string",
                            "description": "Full HTML for a single-file page (saved as `index.html`). Use this or `files`."
                        },
                        "files": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "path": { "type": "string", "description": "Relative path (must include `index.html`)." },
                                    "content": { "type": "string", "description": "UTF-8 file content." }
                                },
                                "required": ["path", "content"]
                            },
                            "description": "Multi-file static site (HTML, CSS, JS, JSON, SVG, CSV, TXT). Must include `index.html`."
                        },
                        "pinned": {
                            "type": "boolean",
                            "description": "If true on 'publish' or 'update', disable 30-day auto-expiry (default: false on publish, preserved on update)."
                        },
                        "id": {
                            "type": "string",
                            "description": "Published page ID (required for 'update', 'delete', 'pin', and 'unpin')."
                        }
                    }
                }),
            },
        ]
    }

    fn tool_status(&self, tool: &str, args: &Value) -> Option<&'static str> {
        match tool {
            TOOL_RUN => Some(
                if args.get("network").and_then(Value::as_bool) == Some(true) {
                    "🧪 Running code in sandbox (network)…"
                } else {
                    "🧪 Running code in sandbox…"
                },
            ),
            TOOL_WORKSPACE => Some("📁 Checking sandbox workspace…"),
            TOOL_PUBLISH_PAGE => Some("🌐 Publishing interactive page…"),
            _ => None,
        }
    }

    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<ToolReply> {
        let settings: Settings = ctx.config.feature("sandbox")?;
        match name {
            TOOL_RUN => run_sandbox(ctx, &settings, asker, args).await,
            TOOL_WORKSPACE => Ok(run_workspace(&settings, asker, args).await?.into()),
            TOOL_PUBLISH_PAGE => Ok(run_publish_page(ctx, &settings, asker, args).await?.into()),
            _ => anyhow::bail!("sandbox has no tool named {name}"),
        }
    }
}

fn workspace_id_for(asker: &Asker) -> String {
    match asker.guild {
        Some(g) => format!("guild_{}", g.get()),
        None => format!("dm_{}", asker.user.get()),
    }
}

async fn run_sandbox(
    ctx: &BotCtx,
    settings: &Settings,
    asker: &Asker,
    args: &Value,
) -> Result<ToolReply> {
    let code = args
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| user_error("`code` is required and cannot be empty"))?
        .to_string();

    let language = match args.get("language").and_then(Value::as_str) {
        Some(raw) => Language::parse(raw).ok_or_else(|| {
            user_error(format!(
                "unsupported language '{raw}' (use python, bash, or node)"
            ))
        })?,
        None => Language::Python,
    };
    let network = args
        .get("network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(settings.timeout_secs)
        .clamp(1, MAX_TIMEOUT_SECS);

    let send_files = parse_rel_list(args.get("send_files"), MAX_SEND_FILES, "send_files")?;
    let inspect_images = parse_rel_list(
        args.get("inspect_images"),
        MAX_INSPECT_IMAGES,
        "inspect_images",
    )?;

    let mut fetch_outputs = Vec::new();
    let mut fetch_seen = HashSet::new();
    for p in send_files.iter().chain(inspect_images.iter()) {
        if fetch_seen.insert(p.clone()) {
            fetch_outputs.push(p.clone());
        }
    }

    // Optionally stage Discord attachments from this message / replied message / explicit IDs.
    let include_attachments = args
        .get("include_attachments")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explicit_ids: Vec<String> = args
        .get("message_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let (staged_inputs, staged_names) = if include_attachments || !explicit_ids.is_empty() {
        stage_discord_attachments(ctx, settings, asker, include_attachments, &explicit_ids).await?
    } else {
        (Vec::new(), Vec::new())
    };

    let client = settings.client();
    let req = RunRequest {
        user_id: asker.user.get().to_string(),
        workspace_id: Some(workspace_id_for(asker)),
        language,
        code,
        stdin_text: None,
        network,
        timeout_secs,
        inputs: Vec::new(),
        fetch_outputs,
    };

    let res = client.run(req, staged_inputs).await.map_err(|err| {
        warn!(channel = %asker.channel, user = %asker.user, "sandbox_run failed: {err:#}");
        user_error(format!("Sandbox execution failed: {err:#}"))
    })?;

    let mut files_by_path: std::collections::HashMap<String, Vec<u8>> =
        res.files.into_iter().map(|f| (f.path, f.data)).collect();

    let max_attach = ctx.upload_limit(asker.guild);
    let mut reply_files = Vec::new();
    for path in &send_files {
        let Some(data) = files_by_path.get(path) else {
            continue;
        };
        if data.is_empty() {
            return Err(user_error(format!(
                "Output file '/work/out/{path}' was empty."
            )));
        }
        if data.len() > max_attach {
            return Err(user_error(format!(
                "Output file '/work/out/{path}' is {:.1} MiB, exceeding this server's {} MiB Discord cap. Compress or split it first.",
                data.len() as f64 / (1024.0 * 1024.0),
                max_attach / (1024 * 1024),
            )));
        }
        let file_name = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("output.bin")
            .to_string();
        reply_files.push(ReplyFile {
            note: format!("[Sandbox output: {file_name}]"),
            name: file_name,
            data: data.clone(),
        });
    }

    let mut reply_images = Vec::new();
    let mut skipped_inspect = Vec::new();
    for path in &inspect_images {
        let Some(data) = files_by_path.remove(path) else {
            continue;
        };
        if data.len() > MAX_INSPECT_IMAGE_BYTES {
            skipped_inspect.push(format!(
                "{path} ({} > {} inspect cap)",
                fmt_bytes(data.len() as u64),
                fmt_bytes(MAX_INSPECT_IMAGE_BYTES as u64),
            ));
            continue;
        }
        if let Some(mime) = image_mime_for(path) {
            reply_images.push(ModelImage { mime, data });
        }
    }

    let meta = res.meta;
    let mut lines = Vec::new();
    if meta.timed_out {
        lines.push(format!(
            "Timed out after {}s (killed). Duration: {}ms",
            timeout_secs, meta.duration_ms
        ));
    } else {
        lines.push(format!(
            "Exit code: {} ({}ms)",
            meta.exit_code, meta.duration_ms
        ));
    }
    if !staged_names.is_empty() {
        lines.push(format!(
            "Staged into /work/inputs/: {}",
            staged_names.join(", ")
        ));
    }
    if !meta.stdout.is_empty() {
        let trunc = if meta.stdout_truncated {
            " [truncated]"
        } else {
            ""
        };
        lines.push(format!(
            "stdout{trunc}:\n{}",
            trim_chars(&meta.stdout, MAX_OUTPUT_CHARS)
        ));
    }
    if !meta.stderr.is_empty() {
        let trunc = if meta.stderr_truncated {
            " [truncated]"
        } else {
            ""
        };
        lines.push(format!(
            "stderr{trunc}:\n{}",
            trim_chars(&meta.stderr, MAX_OUTPUT_CHARS)
        ));
    }
    if !meta.output_files.is_empty() {
        let listed: Vec<String> = meta
            .output_files
            .iter()
            .map(|f| format!("{} ({})", f.path, fmt_bytes(f.size)))
            .collect();
        lines.push(format!("Files in /work/out/: {}", listed.join(", ")));
    }
    if !reply_files.is_empty() {
        let names: Vec<&str> = reply_files.iter().map(|f| f.name.as_str()).collect();
        lines.push(format!("Attached to Discord reply: {}", names.join(", ")));
    }
    if !reply_images.is_empty() {
        lines.push(format!(
            "Returned {} image(s) for your visual inspection.",
            reply_images.len()
        ));
    }
    if !skipped_inspect.is_empty() {
        lines.push(format!(
            "Skipped oversized inspect_images: {}",
            skipped_inspect.join(", ")
        ));
    }
    if network {
        lines.push(format!(
            "Network audit: {} transferred across {} host(s){}.",
            fmt_bytes(meta.network_bytes),
            meta.network_hosts.len(),
            if meta.blocked_requests > 0 {
                format!(" ({} blocked)", meta.blocked_requests)
            } else {
                String::new()
            }
        ));
    }

    info!(
        channel = %asker.channel,
        user = %asker.user,
        lang = language.as_str(),
        network,
        exit = meta.exit_code,
        ms = meta.duration_ms,
        attached = reply_files.len(),
        inspected = reply_images.len(),
        "sandbox_run completed"
    );

    Ok(ToolReply {
        text: lines.join("\n\n"),
        images: reply_images,
        files: reply_files,
        opened: Vec::new(),
    })
}

async fn stage_discord_attachments(
    ctx: &BotCtx,
    settings: &Settings,
    asker: &Asker,
    include_current: bool,
    explicit_ids: &[String],
) -> Result<(Vec<InputSource>, Vec<String>)> {
    let mut target_ids: Vec<MessageId> = Vec::new();
    let mut seen_ids = HashSet::new();

    if include_current && seen_ids.insert(asker.message) {
        target_ids.push(asker.message);
    }
    for raw in explicit_ids {
        let parsed: u64 = raw
            .trim()
            .parse()
            .map_err(|_| user_error(format!("invalid message ID '{raw}'")))?;
        let mid = MessageId::new(parsed);
        if seen_ids.insert(mid) {
            target_ids.push(mid);
        }
    }

    let mut urls: Vec<(String, String)> = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut push_msg_attachments = |msg: &crate::util::discord::Message| {
        for att in &msg.attachments {
            if urls.len() >= MAX_STAGED_ATTACHMENTS {
                break;
            }
            if seen_urls.insert(att.url.clone()) {
                urls.push((att.filename.clone(), att.url.clone()));
            }
        }
    };

    for mid in target_ids {
        let msg = get_message(&ctx.http, asker.channel, mid)
            .await
            .with_context(|| format!("fetching message {mid}"))?;
        push_msg_attachments(&msg);
        if include_current
            && mid == asker.message
            && let Some(ref_msg) = msg.referenced_message.as_deref()
        {
            push_msg_attachments(ref_msg);
        }
    }

    let per_file_cap = settings
        .max_input_bytes
        .clamp(1024 * 1024, MAX_TOTAL_DOWNLOAD_BYTES);
    let mut total = 0usize;
    let mut sources = Vec::with_capacity(urls.len());
    let mut names = Vec::with_capacity(urls.len());
    let mut used_names = HashSet::new();

    for (idx, (raw_name, url)) in urls.into_iter().enumerate() {
        let remaining = MAX_TOTAL_DOWNLOAD_BYTES.saturating_sub(total);
        if remaining == 0 {
            break;
        }
        let cap = per_file_cap.min(remaining);
        let bytes = media::download(&url, cap).await.map_err(|err| {
            user_error(format!(
                "Could not download attachment '{raw_name}': {err:#}"
            ))
        })?;
        total = total.saturating_add(bytes.len());
        let safe_name = unique_input_name(&raw_name, idx, &mut used_names);
        names.push(safe_name.clone());
        sources.push(InputSource::Bytes {
            name: safe_name,
            data: bytes,
        });
    }

    Ok((sources, names))
}

fn unique_input_name(raw: &str, idx: usize, used: &mut HashSet<String>) -> String {
    let base: String = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let candidate = if base.is_empty() || base.starts_with('.') {
        format!("input_{idx}.bin")
    } else {
        base
    };
    if used.insert(candidate.clone()) {
        return candidate;
    }
    let numbered = format!("{idx}_{candidate}");
    used.insert(numbered.clone());
    numbered
}

async fn run_workspace(settings: &Settings, asker: &Asker, args: &Value) -> Result<String> {
    let action_str = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("list")
        .trim()
        .to_ascii_lowercase();
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let action = match action_str.as_str() {
        "list" => WorkspaceAction::List { path },
        "usage" => WorkspaceAction::Usage,
        "read" => {
            let p = path.ok_or_else(|| user_error("`path` is required for action 'read'"))?;
            WorkspaceAction::Read {
                path: p,
                max_bytes: None,
            }
        }
        "delete" => {
            let p = path.ok_or_else(|| user_error("`path` is required for action 'delete'"))?;
            WorkspaceAction::Delete { path: p }
        }
        other => {
            return Err(user_error(format!(
                "unsupported workspace action '{other}' (use list, read, delete, or usage)"
            )));
        }
    };

    let req = WorkspaceRequest {
        workspace_id: workspace_id_for(asker),
        action,
    };
    let resp = settings
        .client()
        .workspace(req)
        .await
        .map_err(|err| user_error(format!("Workspace error: {err:#}")))?;

    let usage_line = format!(
        "Workspace usage: {} / {}",
        fmt_bytes(resp.used_bytes),
        fmt_bytes(resp.quota_bytes)
    );

    if resp.deleted {
        return Ok(format!("Deleted from /workspace.\n{usage_line}"));
    }
    if let Some(content) = resp.content {
        let note = if resp.truncated { " [truncated]" } else { "" };
        return Ok(format!("{usage_line}\nContent{note}:\n{content}"));
    }
    if action_str == "usage" {
        return Ok(usage_line);
    }
    if resp.entries.is_empty() {
        return Ok(format!("/workspace is empty.\n{usage_line}"));
    }
    let mut out = vec![usage_line];
    for e in &resp.entries {
        if e.is_dir {
            out.push(format!("- {}", e.path));
        } else {
            out.push(format!("- {} ({})", e.path, fmt_bytes(e.size)));
        }
    }
    if resp.truncated {
        out.push("… (more files omitted)".to_string());
    }
    Ok(out.join("\n"))
}

fn page_caller_for(ctx: &BotCtx, asker: &Asker) -> PageCaller {
    PageCaller::new(
        asker.guild.map(|g| g.get()),
        asker.user.get(),
        ctx.is_admin(asker.user),
        ctx.is_owner(asker.user),
        ctx.app_owners.iter().map(|id| id.get()).collect(),
    )
}

async fn run_publish_page(
    ctx: &BotCtx,
    settings: &Settings,
    asker: &Asker,
    args: &Value,
) -> Result<String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("publish")
        .trim()
        .to_ascii_lowercase();
    let store = settings.page_store();
    let caller = page_caller_for(ctx, asker);

    match action.as_str() {
        "publish" => {
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| user_error("`title` is required for action 'publish'"))?
                .to_string();
            let slug = args
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let pinned = args.get("pinned").and_then(Value::as_bool).unwrap_or(false);

            let mut files = Vec::new();
            if let Some(html) = args.get("html").and_then(Value::as_str) {
                files.push(PageFile {
                    path: "index.html".to_string(),
                    bytes: html.as_bytes().to_vec(),
                });
            }
            if let Some(arr) = args.get("files").and_then(Value::as_array) {
                for item in arr {
                    let path = item
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| user_error("each entry in `files` needs `path`"))?;
                    let content = item
                        .get("content")
                        .and_then(Value::as_str)
                        .ok_or_else(|| user_error("each entry in `files` needs `content`"))?;
                    files.push(PageFile {
                        path: path.to_string(),
                        bytes: content.as_bytes().to_vec(),
                    });
                }
            }
            if files.is_empty() {
                return Err(user_error(
                    "provide `html` or `files` (including `index.html`) to publish",
                ));
            }

            let st = store.clone();
            let meta = tokio::task::spawn_blocking(move || {
                st.publish(&title, slug.as_deref(), &caller, pinned, files)
            })
            .await
            .context("publish task panicked")?
            .map_err(|err| user_error(format!("Could not publish page: {err:#}")))?;

            let url = store.url_for(&meta.id);
            let expiry = match meta.expires_at {
                Some(ts) => format!("expires {}", fmt_date(ts)),
                None => "pinned (no expiry)".to_string(),
            };
            info!(
                channel = %asker.channel,
                user = %asker.user,
                page_id = %meta.id,
                bytes = meta.bytes,
                pinned = meta.pinned,
                "published interactive page"
            );
            Ok(format!(
                "Published \"{}\" ({}, {expiry})\nID: `{}`\nURL: {url}",
                meta.title,
                fmt_bytes(meta.bytes as u64),
                meta.id
            ))
        }
        "update" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| user_error("`id` is required for action 'update'"))?
                .to_string();
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let pinned = args.get("pinned").and_then(Value::as_bool);

            let mut files = Vec::new();
            if let Some(html) = args.get("html").and_then(Value::as_str) {
                files.push(PageFile {
                    path: "index.html".to_string(),
                    bytes: html.as_bytes().to_vec(),
                });
            }
            if let Some(arr) = args.get("files").and_then(Value::as_array) {
                for item in arr {
                    let path = item
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| user_error("each entry in `files` needs `path`"))?;
                    let content = item
                        .get("content")
                        .and_then(Value::as_str)
                        .ok_or_else(|| user_error("each entry in `files` needs `content`"))?;
                    files.push(PageFile {
                        path: path.to_string(),
                        bytes: content.as_bytes().to_vec(),
                    });
                }
            }
            if files.is_empty() {
                return Err(user_error(
                    "provide `html` or `files` (including `index.html`) to update",
                ));
            }

            let st = store.clone();
            let meta = tokio::task::spawn_blocking(move || {
                st.update(&id, &caller, title.as_deref(), pinned, files)
            })
            .await
            .context("update page task panicked")?
            .map_err(|err| user_error(format!("Could not update page: {err:#}")))?;

            let url = store.url_for(&meta.id);
            let expiry = match meta.expires_at {
                Some(ts) => format!("expires {}", fmt_date(ts)),
                None => "pinned (no expiry)".to_string(),
            };
            info!(
                channel = %asker.channel,
                user = %asker.user,
                page_id = %meta.id,
                bytes = meta.bytes,
                pinned = meta.pinned,
                "updated published page in-place"
            );
            Ok(format!(
                "Updated \"{}\" in-place ({}, {expiry})\nID: `{}`\nURL: {url}",
                meta.title,
                fmt_bytes(meta.bytes as u64),
                meta.id
            ))
        }
        "list" => {
            let st = store.clone();
            let list = tokio::task::spawn_blocking(move || st.list(&caller))
                .await
                .context("list pages task panicked")?
                .map_err(|err| user_error(format!("Could not list pages: {err:#}")))?;
            if list.is_empty() {
                return Ok(if asker.guild.is_some() {
                    "No published pages in this server yet.".to_string()
                } else {
                    "You have no published DM pages yet.".to_string()
                });
            }
            let mut lines = Vec::with_capacity(list.len());
            for m in list {
                let status = if m.pinned {
                    "pinned".to_string()
                } else if let Some(exp) = m.expires_at {
                    format!("expires {}", fmt_date(exp))
                } else {
                    "active".to_string()
                };
                lines.push(format!(
                    "- `{}` — \"{}\" ({}, {status}) → {}",
                    m.id,
                    m.title,
                    fmt_bytes(m.bytes as u64),
                    store.url_for(&m.id)
                ));
            }
            Ok(lines.join("\n"))
        }
        "delete" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| user_error("`id` is required for action 'delete'"))?
                .to_string();
            let st = store.clone();
            let meta = tokio::task::spawn_blocking(move || st.delete(&id, &caller))
                .await
                .context("delete page task panicked")?
                .map_err(|err| user_error(format!("Could not delete page: {err:#}")))?;
            Ok(format!(
                "Deleted published page `{}` (\"{}\").",
                meta.id, meta.title
            ))
        }
        "pin" | "unpin" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| user_error("`id` is required for pin/unpin"))?
                .to_string();
            let pinned = action == "pin";
            let st = store.clone();
            let meta = tokio::task::spawn_blocking(move || st.set_pinned(&id, &caller, pinned))
                .await
                .context("pin page task panicked")?
                .map_err(|err| user_error(format!("Could not update page: {err:#}")))?;
            Ok(if pinned {
                format!(
                    "Pinned `{}` (\"{}\") — it will not auto-expire.",
                    meta.id, meta.title
                )
            } else {
                format!(
                    "Unpinned `{}` (\"{}\") — expires {}.",
                    meta.id,
                    meta.title,
                    meta.expires_at.map(fmt_date).unwrap_or_default()
                )
            })
        }
        other => Err(user_error(format!(
            "unsupported publish_page action '{other}' (use publish, update, list, delete, pin, or unpin)"
        ))),
    }
}

fn parse_rel_list(val: Option<&Value>, max: usize, field: &str) -> Result<Vec<String>> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    if arr.len() > max {
        return Err(user_error(format!("`{field}` accepts at most {max} paths")));
    }
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let raw = item
            .as_str()
            .ok_or_else(|| user_error(format!("every entry in `{field}` must be a string")))?;
        // Strip accidental `/work/out/` or `out/` prefix if the model passed it.
        let stripped = raw
            .trim()
            .trim_start_matches("/work/out/")
            .trim_start_matches("out/");
        let clean = sanitize_rel_path(stripped)
            .map_err(|e| user_error(format!("invalid path in `{field}`: {e}")))?;
        out.push(clean.to_string_lossy().into_owned());
    }
    Ok(out)
}

fn image_mime_for(path: &str) -> Option<&'static str> {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)?;
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

fn trim_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut s: String = text.chars().take(max).collect();
    s.push_str("\n… [truncated]");
    s
}

fn fmt_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn fmt_date(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| ts.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_rel_list_strips_work_out_prefix_and_blocks_traversal() {
        let val = json!(["/work/out/chart.png", "out/sub/plot.png", "report.pdf"]);
        assert_eq!(
            parse_rel_list(Some(&val), 4, "send_files").unwrap(),
            vec!["chart.png", "sub/plot.png", "report.pdf"]
        );
        let bad = json!(["../etc/passwd"]);
        assert!(parse_rel_list(Some(&bad), 4, "send_files").is_err());
    }

    #[test]
    fn unique_input_name_sanitizes_and_deduplicates() {
        let mut used = HashSet::new();
        assert_eq!(
            unique_input_name("my video (1).mp4", 0, &mut used),
            "my_video__1_.mp4"
        );
        assert_eq!(
            unique_input_name("my video (1).mp4", 1, &mut used),
            "1_my_video__1_.mp4"
        );
        assert_eq!(unique_input_name(".hidden", 2, &mut used), "input_2.bin");
    }
}
