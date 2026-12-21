//! Hardened gVisor Linux sandbox workspace and interactive static page publishing.
//!
//! Exposes three chat tools:
//! - `sandbox_run`: execute Python, Bash, or Node.js inside an isolated gVisor container
//!   managed by `vivy-sandboxd` (offline by default; opt-in SSRF-proxied HTTP/HTTPS).
//! - `sandbox_workspace`: fast host-side list/read/delete/quota inspection of persistent
//!   `/workspace` files without spawning a container.
//! - `publish_page`: publish self-contained interactive HTML/CSS/JS pages (with locally
//!   vendored libraries under `/vendor/`) to Caddy on `pages.kirei.moe`.

pub mod workspace_ui;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Context as _;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};
use twilight_model::channel::message::component::ButtonStyle;
use twilight_util::builder::message::ButtonBuilder;

use crate::ai::{ReplyFile, ToolConcurrency, ToolDef, ToolReply};
use crate::core::interaction::{ComponentInteraction, Respond as _};
use crate::core::{
    Asker, BotCtx, DashboardCtx, DashboardGroup, DashboardSummary, DashboardTab, Feature, Result,
    Stat, user_error,
};
use crate::util::count;
use crate::util::discord::{
    Draft, GuildId, UserId, button, buttons, dashboard_back_button, emoji, menu, menu_option,
    menu_row, no_pings, v2_container, v2_separator, v2_text,
};
use crate::util::media::{
    ModelImage, StageAttachmentLimits, image_mime_for, stage_discord_attachments,
};
use crate::util::pages::{self, PageCaller, PageFile, PageMeta, PageStore};
use crate::util::sandbox::{
    DEFAULT_TIMEOUT_SECS, InputSource, Language, MAX_TIMEOUT_SECS, RunRequest, SandboxClient,
    WorkspaceAction, WorkspaceRequest, sanitize_rel_path,
};

const TOOL_RUN: &str = "sandbox_run";
const TOOL_WORKSPACE: &str = "sandbox_workspace";
const TOOL_PUBLISH_PAGE: &str = "publish_page";
const PAGES_ACCENT: u32 = 0x2bc4b4;
const PAGES_PER_VIEW: usize = 6;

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
    /// Legacy fallback fields tolerated without unknown-key warnings; prefer top-level `[pages]`.
    #[allow(dead_code)]
    pub pages_dir: Option<String>,
    #[allow(dead_code)]
    pub pages_base_url: Option<String>,
    #[allow(dead_code)]
    pub page_ttl_days: Option<u64>,
    #[allow(dead_code)]
    pub max_page_bytes: Option<usize>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            socket: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            pages_dir: None,
            pages_base_url: None,
            page_ttl_days: None,
            max_page_bytes: None,
        }
    }
}

impl Settings {
    fn client(&self) -> SandboxClient {
        SandboxClient::from_config(self.socket.as_deref())
    }
}

pub struct Sandbox;

#[async_trait]
impl Feature for Sandbox {
    fn name(&self) -> &'static str {
        "sandbox"
    }

    async fn start(&self, ctx: &BotCtx) -> Result<()> {
        let _settings: Settings = ctx.config.feature("sandbox")?;
        Ok(())
    }

    fn dashboard_tabs(&self, ctx: &BotCtx, req: &DashboardCtx) -> Vec<DashboardTab> {
        let mut out = vec![pages_tab()];
        if workspace_ui::is_authorized(ctx, req.user) {
            out.push(workspace_ui::workspace_tab());
        }
        out
    }

    async fn dashboard_summaries(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
    ) -> Result<Vec<DashboardSummary>> {
        let store = PageStore::from_config(&ctx.config);
        let caller = page_caller_for_ids(ctx, req.guild, req.user);
        let list = load_pages(&store, &caller).await?;
        let detail = if list.is_empty() {
            "No published pages".to_string()
        } else {
            let pinned = list.iter().filter(|m| m.pinned).count();
            if pinned > 0 {
                format!("{} ({pinned} pinned)", count(list.len(), "published page"))
            } else {
                count(list.len(), "published page")
            }
        };
        let mut out = vec![DashboardSummary {
            tab: pages_tab(),
            detail,
        }];
        if workspace_ui::is_authorized(ctx, req.user) {
            out.push(DashboardSummary {
                tab: workspace_ui::workspace_tab(),
                detail: workspace_ui::dashboard_summary(ctx, req).await,
            });
        }
        Ok(out)
    }

    async fn render_dashboard_tab(
        &self,
        ctx: &BotCtx,
        req: &DashboardCtx,
        tab: &str,
    ) -> Result<Option<Draft>> {
        match tab {
            "pages" => {
                let store = PageStore::from_config(&ctx.config);
                let caller = page_caller_for_ids(ctx, req.guild, req.user);
                let list = load_pages(&store, &caller).await?;
                Ok(Some(render_pages_list(&store, &caller, &list, 0, None)))
            }
            "workspace" => Ok(Some(workspace_ui::render_dashboard_tab(ctx, req).await?)),
            _ => Ok(None),
        }
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        i: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        if action.starts_with("ws:") {
            return workspace_ui::handle_component(ctx, i, action).await;
        }
        handle_pages_component(ctx, i, action).await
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
        let mut stats = vec![Stat::new("Sandbox", value)];
        if ctx.config.has_pages() {
            let store = PageStore::from_config(&ctx.config);
            if let Ok(Ok(total)) = tokio::task::spawn_blocking(move || store.total_count()).await {
                stats.push(Stat::new(
                    "Published pages",
                    format!("{total} / {}", crate::util::pages::MAX_TOTAL_PAGES),
                ));
            }
        }
        Ok(stats)
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: TOOL_RUN,
                description: "Run Python, Bash, or Node.js in a hardened gVisor sandbox for charts, PDFs, ffmpeg video/audio editing, Playwright screenshots/browsing, offline Kokoro TTS, data analysis, and persistent `/workspace` files (ephemeral `/work`, outputs in `/work/out/`, staged attachments in `/work/inputs/`, persistent server dir `/workspace` 4 GiB). \
Preinstalled: numpy, pandas, duckdb, scipy, matplotlib, seaborn, pillow, openpyxl, pypdf, pymupdf (`fitz`), pdfplumber, python-docx, python-pptx, qrcode, beautifulsoup4, lxml, httpx, requests, sympy, cairosvg, typst (Python + `typst` CLI), yt-dlp, ffmpeg, ImageMagick (convert), sox, graphviz, pandoc, sqlite3, jq, rg, node, Playwright Chromium (`import vivy_browse; vivy_browse.fetch_text(url, screenshot='/work/out/shot.png') -> dict(url, title, text, truncated)` / `open_page(url)`), offline Kokoro-82M TTS (`import vivy_tts; vivy_tts.speak(text, '/work/out/a.mp3', voice='af_heart')` / `speak_dialogue(...)` / `voices()`), audio DSP & MIDI (`pedalboard`, `librosa`, `pydub`, `soundfile`, `pyloudnorm`, `noisereduce`, `mutagen`, `pretty_midi`, `mido`, `fluidsynth` with `$SOUNDFONT_PATH`), creative video/art (`cv2`/opencv-headless, `imageio`, `moviepy`, `skimage`, `opensimplex`). \
Offline by default (`network: true` enables SSRF-filtered HTTP/HTTPS). Write `/work/out/page/index.html` (+ optional assets) with `publish_page_title` or `update_page_id` to publish/update on `pages.kirei.moe` in one call.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "language": {
                            "type": "string",
                            "enum": ["python", "bash", "node"],
                            "description": "Interpreter (default: 'python')."
                        },
                        "code": {
                            "type": "string",
                            "description": "Script to execute in `/work`."
                        },
                        "network": {
                            "type": "boolean",
                            "description": "Enable SSRF-proxied public HTTP/HTTPS (default: false)."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "description": "Timeout in seconds (1–180, default: 60)."
                        },
                        "include_attachments": {
                            "type": "boolean",
                            "description": "Stage attachments from the asker's message (and replied-to message) into `/work/inputs/`."
                        },
                        "message_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Extra channel message IDs whose attachments to stage into `/work/inputs/`."
                        },
                        "send_files": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Relative paths under `/work/out/` (<=4 files; server upload cap 20/50/100 MiB) to attach to Discord."
                        },
                        "inspect_images": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Relative paths under `/work/out/` (<=4 PNG/JPG/WebP/GIF) returned visually to you."
                        },
                        "publish_page_title": {
                            "type": "string",
                            "description": "Publish `/work/out/page/` (needs `index.html`) as a new `pages.kirei.moe` page with this title."
                        },
                        "update_page_id": {
                            "type": "string",
                            "description": "Overwrite an existing `pages.kirei.moe` page in place at its same URL with `/work/out/page/`."
                        },
                        "pin_page": {
                            "type": "boolean",
                            "description": "Pin the published/updated page (disable 30-day expiry)."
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
                description: "Publish, update in-place, list, delete, pin, or unpin interactive static web pages on `pages.kirei.moe` (opaque-origin sandbox: `connect-src 'none'`, noindex, 30-day expiry unless pinned). \
Always inline JSON in `<script>` (opaque origin blocks relative `fetch()`). No external CDNs; vendored under `/vendor/`: \
chart.umd.min.js (Chart.js 4), d3.min.js (D3 7), three.min.js, mermaid.min.js, Sortable.min.js, \
tabulator.min.js + tabulator_midnight.min.css, highlight.min.js + highlight-dark.min.css, \
matter.min.js, panzoom.min.js, confetti.browser.min.js, marked.min.js, katex.min.css + katex.min.js, pico.min.css.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["publish", "update", "list", "delete", "pin", "unpin"],
                            "description": "Operation (default: 'publish')."
                        },
                        "title": {
                            "type": "string",
                            "description": "Page title (required for 'publish'; optional rename on 'update')."
                        },
                        "slug": {
                            "type": "string",
                            "description": "Optional lowercase URL slug prefix."
                        },
                        "html": {
                            "type": "string",
                            "description": "Single-file HTML saved as `index.html` (use this or `files`)."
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
                            "description": "Multi-file site (HTML/CSS/JS/JSON/SVG/CSV/TXT; must include `index.html`)."
                        },
                        "pinned": {
                            "type": "boolean",
                            "description": "Disable 30-day auto-expiry (default false on publish, preserved on update)."
                        },
                        "id": {
                            "type": "string",
                            "description": "Page ID (required for update/delete/pin/unpin)."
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

    fn dynamic_tool_status(&self, tool: &str, args: &Value) -> Option<String> {
        match tool {
            TOOL_RUN => {
                let trimmed = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                };
                if let Some(id) = trimmed("update_page_id") {
                    let label = trimmed("publish_page_title").unwrap_or(id);
                    return Some(format!(
                        "🌐 Sandbox updating “{}”…",
                        crate::util::shorten(label, 45)
                    ));
                }
                if let Some(title) = trimmed("publish_page_title") {
                    return Some(format!(
                        "🌐 Sandbox building “{}”…",
                        crate::util::shorten(title, 45)
                    ));
                }
                let lang = match trimmed("language") {
                    Some(raw)
                        if raw.eq_ignore_ascii_case("bash") || raw.eq_ignore_ascii_case("sh") =>
                    {
                        "Bash"
                    }
                    Some(raw)
                        if raw.eq_ignore_ascii_case("node")
                            || raw.eq_ignore_ascii_case("js")
                            || raw.eq_ignore_ascii_case("javascript") =>
                    {
                        "Node.js"
                    }
                    _ => "Python",
                };
                let net = args.get("network").and_then(Value::as_bool) == Some(true);
                Some(if net {
                    format!("🧪 Running {lang} in sandbox (network)…")
                } else {
                    format!("🧪 Running {lang} in sandbox…")
                })
            }
            TOOL_WORKSPACE => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("list");
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                Some(match (action, path) {
                    ("read", Some(p)) => {
                        format!("📄 Reading `/workspace/{}`…", crate::util::shorten(p, 40))
                    }
                    ("delete", Some(p)) => {
                        format!("🗑️ Deleting `/workspace/{}`…", crate::util::shorten(p, 40))
                    }
                    ("usage", _) => "📊 Checking workspace storage usage…".to_string(),
                    ("list", Some(p)) => {
                        format!("📁 Listing `/workspace/{}`…", crate::util::shorten(p, 40))
                    }
                    _ => "📁 Listing sandbox workspace…".to_string(),
                })
            }
            TOOL_PUBLISH_PAGE => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("publish");
                let text = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                };
                Some(match action {
                    "update" => match text("title").or_else(|| text("id")) {
                        Some(label) => {
                            format!("🌐 Updating page “{}”…", crate::util::shorten(label, 45))
                        }
                        None => "🌐 Updating interactive page…".to_string(),
                    },
                    "list" => "🌐 Listing published pages…".to_string(),
                    "pin" => "📌 Pinning published page…".to_string(),
                    "unpin" => "📌 Unpinning published page…".to_string(),
                    "delete" => "🗑️ Deleting published page…".to_string(),
                    _ => match text("title") {
                        Some(title) => {
                            format!("🌐 Publishing “{}”…", crate::util::shorten(title, 45))
                        }
                        None => "🌐 Publishing interactive page…".to_string(),
                    },
                })
            }
            _ => self.tool_status(tool, args).map(str::to_string),
        }
    }

    fn tool_concurrency(&self, tool: &str, args: &Value) -> ToolConcurrency {
        match tool {
            TOOL_WORKSPACE => match args.get("action") {
                None | Some(Value::Null) => ToolConcurrency::ReadOnly,
                Some(Value::String(s)) if matches!(s.as_str(), "list" | "read" | "usage") => {
                    ToolConcurrency::ReadOnly
                }
                _ => ToolConcurrency::Mutating,
            },
            TOOL_PUBLISH_PAGE if args.get("action").and_then(Value::as_str) == Some("list") => {
                ToolConcurrency::ReadOnly
            }
            _ => ToolConcurrency::Mutating,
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
            TOOL_PUBLISH_PAGE => Ok(run_publish_page(ctx, asker, args).await?.into()),
            _ => anyhow::bail!("sandbox has no tool named {name}"),
        }
    }
}

fn pages_tab() -> DashboardTab {
    DashboardTab {
        key: "pages",
        emoji: "🌐",
        label: "Pages",
        order: 30,
        group: DashboardGroup::Personal,
    }
}

fn workspace_id_for(asker: &Asker) -> String {
    crate::util::sandbox::workspace_id_for(asker.guild.map(|g| g.get()), asker.user.get())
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
    let publish_page_title = args
        .get("publish_page_title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let update_page_id = args
        .get("update_page_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let pin_page = args.get("pin_page").and_then(Value::as_bool);
    let expect_page = publish_page_title.is_some() || update_page_id.is_some();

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

    let (staged_inputs, staged_names, stage_warnings) =
        if include_attachments || !explicit_ids.is_empty() {
            let per_file_cap = settings
                .max_input_bytes
                .clamp(1024 * 1024, MAX_TOTAL_DOWNLOAD_BYTES);
            let staged = stage_discord_attachments(
                &ctx.http,
                asker.channel,
                asker.message,
                include_attachments,
                &explicit_ids,
                StageAttachmentLimits {
                    max_files: MAX_STAGED_ATTACHMENTS,
                    max_file_bytes: per_file_cap,
                    max_total_bytes: MAX_TOTAL_DOWNLOAD_BYTES,
                },
            )
            .await
            .map_err(|err| user_error(err.to_string()))?;
            let names: Vec<String> = staged.files.iter().map(|f| f.name.clone()).collect();
            let sources: Vec<InputSource> = staged
                .files
                .into_iter()
                .map(|f| InputSource::Bytes {
                    name: f.name,
                    data: f.data,
                })
                .collect();
            (sources, names, staged.warnings)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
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
        expect_page,
        request_id: None,
    };

    let res = client.run(req, staged_inputs).await.map_err(|err| {
        warn!(channel = %asker.channel, user = %asker.user, "sandbox_run failed: {err:#}");
        user_error(format!("Sandbox execution failed: {err:#}"))
    })?;

    let mut files_by_path: HashMap<String, Vec<u8>> =
        res.files.into_iter().map(|f| (f.path, f.data)).collect();

    let max_attach = ctx.upload_limit(asker.guild);
    let (reply_files, skipped_files) = collect_send_files(&send_files, &files_by_path, max_attach);
    let (reply_images, skipped_inspect) =
        collect_inspect_images(&inspect_images, &mut files_by_path).await;

    // Optionally publish/update `/work/out/page/` straight from disk without re-emitting HTML.
    let mut page_notice: Option<String> = None;
    if expect_page && !res.page_files.is_empty() {
        let store = PageStore::from_config(&ctx.config);
        let caller = page_caller_for(ctx, asker);
        let page_files: Vec<PageFile> = res
            .page_files
            .into_iter()
            .map(|f| PageFile {
                path: f.path,
                bytes: f.data,
            })
            .collect();

        if let Some(page_id) = update_page_id {
            let title_opt = publish_page_title.clone();
            let st = store.clone();
            let updated = tokio::task::spawn_blocking(move || {
                st.update(
                    &page_id,
                    &caller,
                    title_opt.as_deref(),
                    pin_page,
                    page_files,
                )
            })
            .await
            .context("update page task panicked")?;
            match updated {
                Ok(pm) => {
                    let url = store.url_for(&pm.id);
                    info!(
                        channel = %asker.channel,
                        user = %asker.user,
                        page_id = %pm.id,
                        bytes = pm.bytes,
                        "updated published page directly from sandbox_run"
                    );
                    page_notice =
                        Some(pages::format_publish_summary("Updated in-place", &pm, &url));
                }
                Err(err) => {
                    warn!("failed updating page from sandbox_run: {err:#}");
                    page_notice = Some(format!("Page update failed: {err:#}"));
                }
            }
        } else if let Some(title) = publish_page_title {
            let pinned = pin_page.unwrap_or(false);
            let st = store.clone();
            let published = tokio::task::spawn_blocking(move || {
                st.publish(&title, None, &caller, pinned, page_files)
            })
            .await
            .context("publish page task panicked")?;
            match published {
                Ok(pm) => {
                    let url = store.url_for(&pm.id);
                    info!(
                        channel = %asker.channel,
                        user = %asker.user,
                        page_id = %pm.id,
                        bytes = pm.bytes,
                        "published page directly from sandbox_run"
                    );
                    page_notice = Some(pages::format_publish_summary("Published", &pm, &url));
                }
                Err(err) => {
                    warn!("failed publishing page from sandbox_run: {err:#}");
                    page_notice = Some(format!("Page publish failed: {err:#}"));
                }
            }
        }
    } else if expect_page {
        page_notice = Some(
            "Note: no files were written to `/work/out/page/`, so no page was published."
                .to_string(),
        );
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
    if !stage_warnings.is_empty() {
        lines.push(format!(
            "Attachment warnings:\n- {}",
            stage_warnings.join("\n- ")
        ));
    }
    if let Some(notice) = &page_notice {
        lines.push(notice.clone());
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
            .map(|f| format!("{} ({})", f.path, pages::format_bytes(f.size)))
            .collect();
        lines.push(format!("Files in /work/out/: {}", listed.join(", ")));
    }
    if !reply_files.is_empty() {
        let names: Vec<&str> = reply_files.iter().map(|f| f.name.as_str()).collect();
        lines.push(format!("Attached to Discord reply: {}", names.join(", ")));
    }
    if !skipped_files.is_empty() {
        lines.push(format!("Skipped send_files: {}", skipped_files.join(", ")));
    }
    if !reply_images.is_empty() {
        lines.push(format!(
            "Returned {} image(s) for your visual inspection.",
            reply_images.len()
        ));
    }
    if !skipped_inspect.is_empty() {
        lines.push(format!(
            "Skipped inspect_images: {}",
            skipped_inspect.join(", ")
        ));
    }
    if network {
        lines.push(format!(
            "Network audit: {} transferred across {} host(s){}.",
            pages::format_bytes(meta.network_bytes),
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
        skipped = skipped_files.len(),
        inspected = reply_images.len(),
        page = page_notice.is_some(),
        "sandbox_run completed"
    );

    Ok(ToolReply {
        text: lines.join("\n\n"),
        images: reply_images,
        files: reply_files,
        opened: Vec::new(),
    })
}

fn collect_send_files(
    send_files: &[String],
    files_by_path: &HashMap<String, Vec<u8>>,
    max_attach: usize,
) -> (Vec<ReplyFile>, Vec<String>) {
    let mut reply_files = Vec::new();
    let mut skipped_files = Vec::new();
    for path in send_files {
        let Some(data) = files_by_path.get(path) else {
            continue;
        };
        if data.is_empty() {
            skipped_files.push(format!("{path} (empty file)"));
            continue;
        }
        if data.len() > max_attach {
            skipped_files.push(format!(
                "{path} ({} > {} Discord upload limit)",
                pages::format_bytes(data.len() as u64),
                pages::format_bytes(max_attach as u64),
            ));
            continue;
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
    (reply_files, skipped_files)
}

async fn collect_inspect_images(
    inspect_images: &[String],
    files_by_path: &mut HashMap<String, Vec<u8>>,
) -> (Vec<ModelImage>, Vec<String>) {
    let mut reply_images = Vec::new();
    let mut skipped_inspect = Vec::new();
    for path in inspect_images {
        let Some(data) = files_by_path.remove(path) else {
            continue;
        };
        if data.len() > MAX_INSPECT_IMAGE_BYTES {
            skipped_inspect.push(format!(
                "{path} ({} > {} inspect cap)",
                pages::format_bytes(data.len() as u64),
                pages::format_bytes(MAX_INSPECT_IMAGE_BYTES as u64),
            ));
            continue;
        }
        let Some(mime) = image_mime_for(path) else {
            warn!(path = %path, "skipping inspect_image with unsupported extension");
            skipped_inspect.push(format!("{path} (unsupported image format)"));
            continue;
        };
        match crate::util::media::prepare_for_model(ModelImage::new(mime, data)).await {
            Ok(prepared) => reply_images.push(prepared),
            Err(err) => {
                warn!(path = %path, "couldn't prepare inspect_image for model: {err:#}");
                skipped_inspect.push(format!("{path} (failed to prepare image: {err:#})"));
            }
        }
    }
    (reply_images, skipped_inspect)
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
        request_id: None,
    };
    let resp = settings
        .client()
        .workspace(req)
        .await
        .map_err(|err| user_error(format!("Workspace error: {err:#}")))?;

    let usage_line = format!(
        "Workspace usage: {} / {}",
        pages::format_bytes(resp.used_bytes),
        pages::format_bytes(resp.quota_bytes)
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
            out.push(format!("- {} ({})", e.path, pages::format_bytes(e.size)));
        }
    }
    if resp.truncated {
        out.push("… (more files omitted)".to_string());
    }
    Ok(out.join("\n"))
}

fn page_caller_for_ids(ctx: &BotCtx, guild: Option<GuildId>, user: UserId) -> PageCaller {
    PageCaller::new(
        guild.map(|g| g.get()),
        user.get(),
        ctx.can_admin(user),
        ctx.is_owner(user),
        ctx.app_owners.iter().map(|id| id.get()).collect(),
    )
}

fn page_caller_for(ctx: &BotCtx, asker: &Asker) -> PageCaller {
    page_caller_for_ids(ctx, asker.guild, asker.user)
}

async fn run_publish_page(ctx: &BotCtx, asker: &Asker, args: &Value) -> Result<String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("publish")
        .trim()
        .to_ascii_lowercase();
    let store = PageStore::from_config(&ctx.config);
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
            info!(
                channel = %asker.channel,
                user = %asker.user,
                page_id = %meta.id,
                bytes = meta.bytes,
                pinned = meta.pinned,
                "published interactive page"
            );
            Ok(pages::format_publish_summary("Published", &meta, &url))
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
            info!(
                channel = %asker.channel,
                user = %asker.user,
                page_id = %meta.id,
                bytes = meta.bytes,
                pinned = meta.pinned,
                "updated published page in-place"
            );
            Ok(pages::format_publish_summary(
                "Updated in-place",
                &meta,
                &url,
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
                let status = pages::format_expiry_discord(&m);
                lines.push(format!(
                    "- `{}` — \"{}\" ({}, {status}) → {}",
                    m.id,
                    m.title,
                    pages::format_bytes(m.bytes as u64),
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
                    "Unpinned `{}` (\"{}\") — {}.",
                    meta.id,
                    meta.title,
                    pages::format_expiry_discord(&meta)
                )
            })
        }
        other => Err(user_error(format!(
            "unsupported publish_page action '{other}' (use publish, update, list, delete, pin, or unpin)"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Ephemeral Components V2 `/pages` manager
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum PagesAction {
    List {
        page: usize,
    },
    Select {
        page: usize,
    },
    View {
        page: usize,
        id: String,
    },
    Pin {
        page: usize,
        id: String,
        pinned: bool,
    },
    DeleteAsk {
        page: usize,
        id: String,
    },
    DeleteConfirm {
        page: usize,
        id: String,
    },
    Share {
        page: usize,
        id: String,
    },
}

fn escape_md_link_label(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

fn parse_pages_action(action: &str) -> Option<PagesAction> {
    let rest = action.strip_prefix("pages:")?;
    let mut parts = rest.splitn(3, ':');
    let op = parts.next()?;
    match op {
        "list" | "prev" | "next" | "refresh" => Some(PagesAction::List {
            page: parts.next()?.parse().ok()?,
        }),
        "select" => Some(PagesAction::Select {
            page: parts.next()?.parse().ok()?,
        }),
        "view" => Some(PagesAction::View {
            page: parts.next()?.parse().ok()?,
            id: parts.next()?.to_string(),
        }),
        "pin" => Some(PagesAction::Pin {
            page: parts.next()?.parse().ok()?,
            id: parts.next()?.to_string(),
            pinned: true,
        }),
        "unpin" => Some(PagesAction::Pin {
            page: parts.next()?.parse().ok()?,
            id: parts.next()?.to_string(),
            pinned: false,
        }),
        "del" => Some(PagesAction::DeleteAsk {
            page: parts.next()?.parse().ok()?,
            id: parts.next()?.to_string(),
        }),
        "delok" => Some(PagesAction::DeleteConfirm {
            page: parts.next()?.parse().ok()?,
            id: parts.next()?.to_string(),
        }),
        "share" => Some(PagesAction::Share {
            page: parts.next()?.parse().ok()?,
            id: parts.next()?.to_string(),
        }),
        _ => None,
    }
}

async fn handle_pages_component(
    ctx: &BotCtx,
    i: &ComponentInteraction,
    action: &str,
) -> Result<()> {
    let Some(parsed) = parse_pages_action(action) else {
        return Err(user_error("That Pages button is no longer valid."));
    };
    i.defer(ctx).await?;
    let store = PageStore::from_config(&ctx.config);
    let caller = page_caller_for_ids(ctx, i.guild_id, i.user.id);

    let draft = match parsed {
        PagesAction::List { page } => {
            let list = load_pages(&store, &caller).await?;
            render_pages_list(&store, &caller, &list, page, None)
        }
        PagesAction::Select { page } => {
            let selected_id = i
                .values
                .first()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| user_error("Select a page first."))?;
            let list = load_pages(&store, &caller).await?;
            match list.iter().find(|m| m.id == selected_id) {
                Some(meta) => render_page_detail(&store, &caller, meta, page, false, None),
                None => render_pages_list(
                    &store,
                    &caller,
                    &list,
                    page,
                    Some("That page no longer exists."),
                ),
            }
        }
        PagesAction::View { page, id } => {
            let list = load_pages(&store, &caller).await?;
            if list.len() == 1 && list[0].id == id {
                render_pages_list(&store, &caller, &list, 0, None)
            } else {
                match list.iter().find(|m| m.id == id) {
                    Some(meta) => render_page_detail(&store, &caller, meta, page, false, None),
                    None => render_pages_list(
                        &store,
                        &caller,
                        &list,
                        page,
                        Some("That page no longer exists."),
                    ),
                }
            }
        }
        PagesAction::Pin { page, id, pinned } => {
            let st = store.clone();
            let caller_c = caller.clone();
            let id_c = id.clone();
            let res = tokio::task::spawn_blocking(move || st.set_pinned(&id_c, &caller_c, pinned))
                .await
                .context("pin page task panicked")?;
            let list = load_pages(&store, &caller).await?;
            match res {
                Ok(meta) => {
                    let note = if pinned {
                        "📌 Pinned — this page will not auto-expire."
                    } else {
                        "📍 Unpinned — auto-expiry restored."
                    };
                    if list.len() == 1 {
                        render_pages_list(&store, &caller, &list, 0, Some(note))
                    } else {
                        render_page_detail(&store, &caller, &meta, page, false, Some(note))
                    }
                }
                Err(err) => {
                    let msg = format!("⚠️ {err:#}");
                    if let Some(meta) = list.iter().find(|m| m.id == id) {
                        render_page_detail(&store, &caller, meta, page, false, Some(&msg))
                    } else {
                        render_pages_list(&store, &caller, &list, page, Some(&msg))
                    }
                }
            }
        }
        PagesAction::DeleteAsk { page, id } => {
            let list = load_pages(&store, &caller).await?;
            match list.iter().find(|m| m.id == id) {
                Some(meta) if PageStore::can_mutate(meta, &caller) => {
                    render_page_detail(&store, &caller, meta, page, true, None)
                }
                Some(meta) => render_page_detail(
                    &store,
                    &caller,
                    meta,
                    page,
                    false,
                    Some("⚠️ Only the page author or an authorized admin can delete this page."),
                ),
                None => render_pages_list(
                    &store,
                    &caller,
                    &list,
                    page,
                    Some("That page was already deleted."),
                ),
            }
        }
        PagesAction::DeleteConfirm { page, id } => {
            let st = store.clone();
            let caller_c = caller.clone();
            let id_c = id.clone();
            let res = tokio::task::spawn_blocking(move || st.delete(&id_c, &caller_c))
                .await
                .context("delete page task panicked")?;
            let list = load_pages(&store, &caller).await?;
            match res {
                Ok(meta) => {
                    let note = format!("🗑️ Deleted **{}** (`{}`).", meta.title, meta.id);
                    render_pages_list(&store, &caller, &list, page, Some(&note))
                }
                Err(err) => {
                    let msg = format!("⚠️ {err:#}");
                    render_pages_list(&store, &caller, &list, page, Some(&msg))
                }
            }
        }
        PagesAction::Share { page, id } => {
            let list = load_pages(&store, &caller).await?;
            match list.iter().find(|m| m.id == id) {
                Some(meta) => {
                    let url = store.url_for(&meta.id);
                    let safe_title = escape_md_link_label(&meta.title);
                    let post = format!(
                        "🌐 **[{safe_title}]({url})**\n-# Shared by <@{}> · `{url}`",
                        i.user.id
                    );
                    let note = match Draft::new()
                        .content(post)
                        .allowed_mentions(no_pings())
                        .send(&ctx.http, i.channel_id)
                        .await
                    {
                        Ok(_) => "✅ Shared link to this channel.".to_string(),
                        Err(err) => format!("⚠️ Couldn't share to channel: {err:#}"),
                    };
                    if list.len() == 1 {
                        render_pages_list(&store, &caller, &list, 0, Some(&note))
                    } else {
                        render_page_detail(&store, &caller, meta, page, false, Some(&note))
                    }
                }
                None => render_pages_list(
                    &store,
                    &caller,
                    &list,
                    page,
                    Some("That page no longer exists."),
                ),
            }
        }
    };

    i.edit_response(ctx, draft).await?;
    Ok(())
}

async fn load_pages(store: &PageStore, caller: &PageCaller) -> Result<Vec<PageMeta>> {
    let st = store.clone();
    let c = caller.clone();
    tokio::task::spawn_blocking(move || st.list(&c))
        .await
        .context("list pages task panicked")?
        .map_err(|err| user_error(format!("Could not list pages: {err:#}")))
}

fn render_pages_list(
    store: &PageStore,
    caller: &PageCaller,
    list: &[PageMeta],
    requested_page: usize,
    notice: Option<&str>,
) -> Draft {
    let scope_title = if caller.guild_id.is_some() {
        "Published Server Pages"
    } else {
        "Your Published DM Pages"
    };

    if list.is_empty() {
        let mut body = format!("### 🌐 {scope_title}\nNo published pages yet.");
        if let Some(n) = notice {
            body.push_str(&format!("\n\n{n}"));
        }
        body.push_str(
            "\n\n-# Ask Vivy to build an interactive dashboard, chart, or web tool to publish one here.",
        );
        let children = vec![
            v2_text(body),
            v2_separator(),
            buttons([
                button("sandbox:pages:list:0", "Refresh", ButtonStyle::Secondary)
                    .emoji(emoji("🔄")),
                dashboard_back_button(),
            ]),
        ];
        return Draft::new()
            .v2()
            .ephemeral()
            .allowed_mentions(no_pings())
            .components(vec![v2_container(Some(PAGES_ACCENT), children)]);
    }

    if list.len() == 1 {
        let meta = &list[0];
        let url = store.url_for(&meta.id);
        let safe_title = escape_md_link_label(&meta.title);
        let can_edit = PageStore::can_mutate(meta, caller);
        let status = pages::format_expiry_discord(meta);
        let cap = if caller.guild_id.is_some() {
            pages::MAX_PAGES_PER_GUILD
        } else {
            pages::MAX_PAGES_PER_USER
        };
        let mut body = format!(
            "## 🌐 {scope_title} (1 / {cap})\n**[{safe_title}]({url})**\n`{url}`\n`{}` · {} · {} file(s) · {status}\n-# Created <t:{}:R> by <@{}>",
            meta.id,
            pages::format_bytes(meta.bytes as u64),
            meta.files.len(),
            meta.created_at,
            meta.author_id,
        );
        if let Some(n) = notice {
            body.push_str(&format!("\n\n{n}"));
        }
        let mut row = vec![
            ButtonBuilder::new(ButtonStyle::Link)
                .url(url)
                .label("Open Page"),
            button(
                format!("sandbox:pages:share:0:{}", meta.id),
                "Share",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("📢")),
        ];
        if can_edit {
            let pin_btn = if meta.pinned {
                button(
                    format!("sandbox:pages:unpin:0:{}", meta.id),
                    "Unpin",
                    ButtonStyle::Secondary,
                )
                .emoji(emoji("📍"))
            } else {
                button(
                    format!("sandbox:pages:pin:0:{}", meta.id),
                    "Pin",
                    ButtonStyle::Primary,
                )
                .emoji(emoji("📌"))
            };
            let del_btn = button(
                format!("sandbox:pages:del:0:{}", meta.id),
                "Delete",
                ButtonStyle::Danger,
            )
            .emoji(emoji("🗑️"));
            row.push(pin_btn);
            row.push(del_btn);
        }
        let children = vec![
            v2_text(body),
            v2_separator(),
            buttons(row),
            buttons([
                button("sandbox:pages:list:0", "Refresh", ButtonStyle::Secondary)
                    .emoji(emoji("🔄")),
                dashboard_back_button(),
            ]),
        ];
        return Draft::new()
            .v2()
            .ephemeral()
            .allowed_mentions(no_pings())
            .components(vec![v2_container(Some(PAGES_ACCENT), children)]);
    }

    let total_pages = list.len().div_ceil(PAGES_PER_VIEW).max(1);
    let page = requested_page.min(total_pages - 1);
    let start = page * PAGES_PER_VIEW;
    let slice = &list[start..(start + PAGES_PER_VIEW).min(list.len())];
    let cap = if caller.guild_id.is_some() {
        pages::MAX_PAGES_PER_GUILD
    } else {
        pages::MAX_PAGES_PER_USER
    };

    let mut lines = vec![format!("## 🌐 {scope_title} ({} / {cap})", list.len())];
    if let Some(n) = notice {
        lines.push(n.to_string());
    }
    for m in slice {
        let url = store.url_for(&m.id);
        let safe_title = escape_md_link_label(&m.title);
        let status = pages::format_expiry_discord(m);
        lines.push(format!(
            "- **[{safe_title}]({url})** · {} · {status} · by <@{}>\n  -# ID: `{}`",
            pages::format_bytes(m.bytes as u64),
            m.author_id,
            m.id,
        ));
    }
    if total_pages > 1 {
        lines.push(format!("-# Page {} of {total_pages}", page + 1));
    }

    let options: Vec<_> = slice
        .iter()
        .map(|m| {
            let label = crate::util::shorten(&m.title, 80);
            let status = if m.pinned || m.expires_at.is_none() {
                "Pinned".to_string()
            } else {
                format!("Expires {}", pages::format_date(m.expires_at.unwrap_or(0)))
            };
            let desc = crate::util::shorten(
                &format!("{} · {status}", pages::format_bytes(m.bytes as u64)),
                100,
            );
            menu_option(label, &m.id)
                .emoji(emoji(if m.pinned { "📌" } else { "🌐" }))
                .description(desc)
        })
        .collect();
    let select = menu(format!("sandbox:pages:select:{page}"), options)
        .placeholder("Select a page to Pin/Unpin or Delete…");

    let mut children = vec![v2_text(lines.join("\n")), v2_separator(), menu_row(select)];

    let mut nav = Vec::new();
    if total_pages > 1 {
        nav.push(
            button(
                format!("sandbox:pages:prev:{}", page.saturating_sub(1)),
                "Prev",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("◀"))
            .disabled(page == 0),
        );
        nav.push(
            button(
                format!("sandbox:pages:next:{}", (page + 1).min(total_pages - 1)),
                "Next",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("▶"))
            .disabled(page + 1 >= total_pages),
        );
    }
    nav.push(
        button(
            format!("sandbox:pages:refresh:{page}"),
            "Refresh",
            ButtonStyle::Secondary,
        )
        .emoji(emoji("🔄")),
    );
    nav.push(dashboard_back_button());
    children.push(buttons(nav));

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(Some(PAGES_ACCENT), children)])
}

fn render_page_detail(
    store: &PageStore,
    caller: &PageCaller,
    meta: &PageMeta,
    return_page: usize,
    confirm_delete: bool,
    notice: Option<&str>,
) -> Draft {
    let url = store.url_for(&meta.id);
    let safe_title = escape_md_link_label(&meta.title);
    let can_edit = PageStore::can_mutate(meta, caller);
    let status = pages::format_expiry_discord(meta);
    let files_list = if meta.files.is_empty() {
        String::new()
    } else {
        let shown: Vec<String> = meta
            .files
            .iter()
            .take(8)
            .map(|f| format!("`{f}`"))
            .collect();
        let more = meta.files.len().saturating_sub(shown.len());
        if more > 0 {
            format!("\n**Files:** {} *(+{more} more)*", shown.join(", "))
        } else {
            format!("\n**Files:** {}", shown.join(", "))
        }
    };

    let mut body = format!(
        "## 🌐 {safe_title}\n**Link:** [Open on pages.kirei.moe]({url})\n`{url}`\n**ID:** `{}`\n**Status:** {status}\n**Size:** {} across {} file(s){files_list}\n**Author:** <@{}> · created <t:{}:R>",
        meta.id,
        pages::format_bytes(meta.bytes as u64),
        meta.files.len(),
        meta.author_id,
        meta.created_at,
    );
    if !can_edit {
        body.push_str(
            "\n\n-# Read-only: only the author or an authorized admin can pin or delete this page.",
        );
    }
    if confirm_delete {
        body.push_str(
            "\n\n⚠️ **Delete this page permanently?** Its URL will stop working immediately.",
        );
    }
    if let Some(n) = notice {
        body.push_str(&format!("\n\n{n}"));
    }

    let action_row = if confirm_delete {
        buttons([
            button(
                format!("sandbox:pages:delok:{return_page}:{}", meta.id),
                "Confirm Delete",
                ButtonStyle::Danger,
            )
            .emoji(emoji("⚠️")),
            button(
                format!("sandbox:pages:view:{return_page}:{}", meta.id),
                "Cancel",
                ButtonStyle::Secondary,
            ),
        ])
    } else {
        let mut row = vec![
            ButtonBuilder::new(ButtonStyle::Link)
                .url(url)
                .label("Open Page"),
            button(
                format!("sandbox:pages:share:{return_page}:{}", meta.id),
                "Share",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("📢")),
        ];
        if can_edit {
            let pin_btn = if meta.pinned {
                button(
                    format!("sandbox:pages:unpin:{return_page}:{}", meta.id),
                    "Unpin",
                    ButtonStyle::Secondary,
                )
                .emoji(emoji("📍"))
            } else {
                button(
                    format!("sandbox:pages:pin:{return_page}:{}", meta.id),
                    "Pin",
                    ButtonStyle::Primary,
                )
                .emoji(emoji("📌"))
            };
            let del_btn = button(
                format!("sandbox:pages:del:{return_page}:{}", meta.id),
                "Delete",
                ButtonStyle::Danger,
            )
            .emoji(emoji("🗑️"));
            row.push(pin_btn);
            row.push(del_btn);
        }
        row.push(
            button(
                format!("sandbox:pages:list:{return_page}"),
                "Back",
                ButtonStyle::Secondary,
            )
            .emoji(emoji("⬅️")),
        );
        buttons(row)
    };

    Draft::new()
        .v2()
        .ephemeral()
        .allowed_mentions(no_pings())
        .components(vec![v2_container(
            Some(PAGES_ACCENT),
            vec![v2_text(body), v2_separator(), action_row],
        )])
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

fn trim_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut s: String = text.chars().take(max).collect();
    s.push_str("\n… [truncated]");
    s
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
    fn collect_send_files_skips_empty_and_oversized_without_aborting_valid_outputs() {
        let mut by_path = HashMap::new();
        by_path.insert("ok.png".to_string(), vec![1, 2, 3, 4]);
        by_path.insert("empty.txt".to_string(), Vec::new());
        by_path.insert("huge.mp4".to_string(), vec![0u8; 2048]);

        let send = vec![
            "ok.png".to_string(),
            "empty.txt".to_string(),
            "huge.mp4".to_string(),
        ];
        let (attached, skipped) = collect_send_files(&send, &by_path, 1024);
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].name, "ok.png");
        assert_eq!(skipped.len(), 2);
        assert!(skipped[0].contains("empty.txt"));
        assert!(skipped[1].contains("huge.mp4"));
    }

    #[tokio::test]
    async fn collect_inspect_images_resizes_oversized_and_skips_corrupt() {
        let mut big_png = Vec::new();
        image::DynamicImage::new_rgb8(
            crate::util::media::MAX_TOOL_IMAGE_SIDE * 2,
            crate::util::media::MAX_TOOL_IMAGE_SIDE,
        )
        .write_to(
            &mut std::io::Cursor::new(&mut big_png),
            image::ImageFormat::Png,
        )
        .unwrap();

        let mut by_path = HashMap::new();
        by_path.insert("big.png".to_string(), big_png);
        by_path.insert("bad.png".to_string(), b"not an image".to_vec());
        by_path.insert(
            "too_big.png".to_string(),
            vec![0u8; MAX_INSPECT_IMAGE_BYTES + 1],
        );

        let inspect = vec![
            "big.png".to_string(),
            "bad.png".to_string(),
            "too_big.png".to_string(),
        ];
        let (images, skipped) = collect_inspect_images(&inspect, &mut by_path).await;
        assert_eq!(images.len(), 1);
        let decoded = crate::util::media::decode_bounded(&images[0].data).unwrap();
        assert!(decoded.width() <= crate::util::media::MAX_TOOL_IMAGE_SIDE);
        assert!(decoded.height() <= crate::util::media::MAX_TOOL_IMAGE_SIDE);
        assert!(images[0].data.len() <= crate::util::media::MAX_TOOL_IMAGE_BYTES);
        assert_eq!(skipped.len(), 2);
        assert!(skipped[0].contains("bad.png"));
        assert!(skipped[1].contains("too_big.png"));
    }

    #[test]
    fn tool_definitions_expose_direct_page_publishing_and_csp_warning() {
        let tools = Sandbox.tools();
        let run = tools.iter().find(|t| t.name == TOOL_RUN).unwrap();
        let props = run.parameters["properties"].as_object().unwrap();
        assert!(props.contains_key("publish_page_title"));
        assert!(props.contains_key("update_page_id"));
        assert!(props.contains_key("pin_page"));

        let pub_tool = tools.iter().find(|t| t.name == TOOL_PUBLISH_PAGE).unwrap();
        assert!(pub_tool.description.contains("inline JSON in `<script>`"));
        assert!(pub_tool.description.contains("fetch()"));
    }

    #[test]
    fn pages_action_parser_handles_all_routes() {
        assert_eq!(
            parse_pages_action("pages:list:2"),
            Some(PagesAction::List { page: 2 })
        );
        assert_eq!(
            parse_pages_action("pages:prev:0"),
            Some(PagesAction::List { page: 0 })
        );
        assert_eq!(
            parse_pages_action("pages:next:1"),
            Some(PagesAction::List { page: 1 })
        );
        assert_eq!(
            parse_pages_action("pages:refresh:2"),
            Some(PagesAction::List { page: 2 })
        );
        assert_eq!(
            parse_pages_action("pages:select:0"),
            Some(PagesAction::Select { page: 0 })
        );
        assert_eq!(
            parse_pages_action("pages:pin:1:dash-0123456789abcdef"),
            Some(PagesAction::Pin {
                page: 1,
                id: "dash-0123456789abcdef".into(),
                pinned: true,
            })
        );
        assert_eq!(
            parse_pages_action("pages:unpin:0:dash-0123456789abcdef"),
            Some(PagesAction::Pin {
                page: 0,
                id: "dash-0123456789abcdef".into(),
                pinned: false,
            })
        );
        assert_eq!(
            parse_pages_action("pages:del:0:dash-0123456789abcdef"),
            Some(PagesAction::DeleteAsk {
                page: 0,
                id: "dash-0123456789abcdef".into(),
            })
        );
        assert_eq!(
            parse_pages_action("pages:delok:0:dash-0123456789abcdef"),
            Some(PagesAction::DeleteConfirm {
                page: 0,
                id: "dash-0123456789abcdef".into(),
            })
        );
        assert_eq!(parse_pages_action("other:list:0"), None);
    }

    #[test]
    fn pages_v2_cards_render_empty_single_paginated_and_detail_views() {
        let dir = tempfile::tempdir().unwrap();
        let store = PageStore::new(dir.path(), "https://pages.kirei.moe", 30, 1024 * 1024);
        let author = PageCaller::new(Some(1), 10, false, false, vec![1]);
        let other = PageCaller::new(Some(1), 20, false, false, vec![1]);

        let empty_draft = render_pages_list(&store, &author, &[], 0, None);
        assert!(empty_draft.components.is_some());

        let m1 = PageMeta {
            id: "alpha-0123456789abcdef".into(),
            title: "Alpha Dashboard".into(),
            guild_id: Some(1),
            author_id: 10,
            author_is_owner: false,
            created_at: 1_700_000_000,
            expires_at: Some(1_767_225_600),
            pinned: false,
            bytes: 4096,
            files: vec!["index.html".into()],
        };
        let single_author = render_pages_list(&store, &author, std::slice::from_ref(&m1), 0, None);
        let json_author = serde_json::to_string(&single_author).unwrap();
        assert!(json_author.contains("https://pages.kirei.moe/p/alpha-0123456789abcdef/"));
        assert!(json_author.contains("<t:1767225600:R>"));
        assert!(json_author.contains("sandbox:pages:pin:0:alpha-0123456789abcdef"));

        // Non-author gets a clean read-only detail view with Pin/Delete omitted.
        let detail_other = render_page_detail(&store, &other, &m1, 0, false, None);
        let json_other = serde_json::to_string(&detail_other).unwrap();
        assert!(json_other.contains("Read-only"));
        assert!(!json_other.contains("sandbox:pages:pin:"));
        assert!(!json_other.contains("sandbox:pages:del:"));

        // Confirm delete shows confirm button.
        let confirm = render_page_detail(&store, &author, &m1, 0, true, None);
        let json_confirm = serde_json::to_string(&confirm).unwrap();
        assert!(json_confirm.contains("sandbox:pages:delok:0:alpha-0123456789abcdef"));

        // Multi-page list paginates cleanly with select menu, nav controls, and unique custom_ids
        // on page 0, middle pages, and the last page.
        fn collect_custom_ids(val: &Value, out: &mut Vec<String>) {
            match val {
                Value::Object(map) => {
                    if let Some(id) = map.get("custom_id").and_then(Value::as_str) {
                        out.push(id.to_string());
                    }
                    for v in map.values() {
                        collect_custom_ids(v, out);
                    }
                }
                Value::Array(arr) => {
                    for v in arr {
                        collect_custom_ids(v, out);
                    }
                }
                _ => {}
            }
        }

        let many: Vec<PageMeta> = (0..15)
            .map(|i| PageMeta {
                id: format!("page-{i}-0123456789abcdef"),
                title: format!("Page {i}"),
                guild_id: Some(1),
                author_id: 10,
                author_is_owner: false,
                created_at: 1_700_000_000 + i,
                expires_at: if i % 2 == 0 {
                    None
                } else {
                    Some(1_767_225_600)
                },
                pinned: i % 2 == 0,
                bytes: 2048,
                files: vec!["index.html".into()],
            })
            .collect();
        for p in 0..3 {
            let draft = render_pages_list(&store, &author, &many, p, None);
            let val = serde_json::to_value(&draft).unwrap();
            let mut ids = Vec::new();
            collect_custom_ids(&val, &mut ids);
            let unique: HashSet<&str> = ids.iter().map(String::as_str).collect();
            assert_eq!(
                ids.len(),
                unique.len(),
                "duplicate custom_id on page {p}: {ids:?}"
            );
            for id in &ids {
                assert!(id.len() <= 100, "custom_id too long: {id}");
            }
        }
        let page0 = render_pages_list(&store, &author, &many, 0, None);
        let json_p0 = serde_json::to_string(&page0).unwrap();
        assert!(json_p0.contains("sandbox:pages:select:0"));
        assert!(json_p0.contains("Page 1 of 3"));
        assert!(json_p0.contains("📌 pinned (no expiry)"));
    }

    #[test]
    fn dynamic_tool_status_formats_sandbox_run_and_publish_page_actions() {
        assert_eq!(
            Sandbox.dynamic_tool_status(TOOL_RUN, &json!({})),
            Some("🧪 Running Python in sandbox…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(TOOL_RUN, &json!({"language": "bash", "network": true})),
            Some("🧪 Running Bash in sandbox (network)…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(TOOL_RUN, &json!({"language": "node", "network": false})),
            Some("🧪 Running Node.js in sandbox…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(TOOL_WORKSPACE, &json!({})),
            Some("📁 Listing sandbox workspace…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(
                TOOL_WORKSPACE,
                &json!({"action": "delete", "path": "tmp/old.mp3"})
            ),
            Some("🗑️ Deleting `/workspace/tmp/old.mp3`…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(
                TOOL_PUBLISH_PAGE,
                &json!({"action": "publish", "title": "Server Dashboard"})
            ),
            Some("🌐 Publishing “Server Dashboard”…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(
                TOOL_PUBLISH_PAGE,
                &json!({"action": "update", "id": "dash-1234"})
            ),
            Some("🌐 Updating page “dash-1234”…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(TOOL_PUBLISH_PAGE, &json!({"action": "list"})),
            Some("🌐 Listing published pages…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(TOOL_PUBLISH_PAGE, &json!({"action": "pin"})),
            Some("📌 Pinning published page…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(TOOL_PUBLISH_PAGE, &json!({"action": "unpin"})),
            Some("📌 Unpinning published page…".to_string())
        );
        assert_eq!(
            Sandbox.dynamic_tool_status(TOOL_PUBLISH_PAGE, &json!({"action": "delete"})),
            Some("🗑️ Deleting published page…".to_string())
        );
    }

    #[tokio::test]
    async fn dashboard_tabs_gates_workspace_by_admin_without_sandbox_rpc() {
        use std::sync::Arc;
        use tokio::sync::broadcast;
        use tokio_util::sync::CancellationToken;
        use tokio_util::task::TaskTracker;
        use twilight_cache_inmemory::{DefaultInMemoryCache, ResourceType};

        let db = crate::core::db::Db::open_in_memory().await.unwrap();
        let config = Arc::new(
            crate::core::config::Config::parse(
                r#"
admins = [100]
[features.sandbox]
enabled = true
socket = "/tmp/vivy-nonexistent-sandbox-socket.sock"
"#,
            )
            .unwrap(),
        );
        let http = Arc::new(
            crate::util::discord::Http::builder()
                .token("Bot test".to_string())
                .ratelimiter(None)
                .build(),
        );
        let cache = Arc::new(
            DefaultInMemoryCache::builder()
                .resource_types(ResourceType::empty())
                .build(),
        );
        let (events, _) = broadcast::channel(8);
        let ctx = BotCtx {
            http,
            cache,
            gateway: Arc::new(crate::core::gateway::Gateway::new(Vec::new())),
            application_id: crate::util::discord::ApplicationId::new(1),
            commands: Arc::new(Vec::new()),
            db,
            config,
            ai: crate::ai::Ai::new(None, None, Vec::new(), Vec::new(), None, None),
            web: reqwest::Client::new(),
            events,
            shutdown: CancellationToken::new(),
            tasks: TaskTracker::new(),
            timers: crate::core::Timers::default(),
            features: Arc::new(Vec::new()),
            bot_id: UserId::new(2),
            bot_name: "VivyTest".to_string(),
            app_owners: Arc::new(Vec::new()),
            started_at: chrono::Utc::now(),
        };

        let admin_req = DashboardCtx {
            user: UserId::new(100),
            guild: Some(GuildId::new(10)),
            channel: crate::util::discord::ChannelId::new(20),
            thread_parent: None,
        };
        let admin_tabs: Vec<&str> = Sandbox
            .dashboard_tabs(&ctx, &admin_req)
            .into_iter()
            .map(|t| t.key)
            .collect();
        assert_eq!(admin_tabs, vec!["pages", "workspace"]);

        let user_req = DashboardCtx {
            user: UserId::new(999),
            ..admin_req
        };
        let user_tabs: Vec<&str> = Sandbox
            .dashboard_tabs(&ctx, &user_req)
            .into_iter()
            .map(|t| t.key)
            .collect();
        assert_eq!(user_tabs, vec!["pages"]);
    }

    #[test]
    fn tool_concurrency_classifies_workspace_and_publish_page_accurately() {
        assert_eq!(
            Sandbox.tool_concurrency(TOOL_RUN, &json!({"code": "print(1)"})),
            ToolConcurrency::Mutating
        );
        for args in [
            json!({}),
            json!({"action": null}),
            json!({"action": "list"}),
            json!({"action": "read", "path": "a.txt"}),
            json!({"action": "usage"}),
        ] {
            assert_eq!(
                Sandbox.tool_concurrency(TOOL_WORKSPACE, &args),
                ToolConcurrency::ReadOnly,
                "expected ReadOnly for sandbox_workspace {args}"
            );
        }
        assert_eq!(
            Sandbox.tool_concurrency(TOOL_WORKSPACE, &json!({"action": "delete", "path": "a"})),
            ToolConcurrency::Mutating
        );
        assert_eq!(
            Sandbox.tool_concurrency(TOOL_PUBLISH_PAGE, &json!({"action": "list"})),
            ToolConcurrency::ReadOnly
        );
        for args in [
            json!({}),
            json!({"action": "publish", "title": "x", "html": "<p>hi</p>"}),
            json!({"action": "update", "id": "1"}),
            json!({"action": "delete", "id": "1"}),
            json!({"action": "pin", "id": "1"}),
            json!({"action": "unpin", "id": "1"}),
        ] {
            assert_eq!(
                Sandbox.tool_concurrency(TOOL_PUBLISH_PAGE, &args),
                ToolConcurrency::Mutating,
                "expected Mutating for publish_page {args}"
            );
        }
    }
}
