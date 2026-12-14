//! Owner-only Antigravity CLI subagent worker (`antigravity_task`).
//!
//! Delegates heavy multi-step coding, data/spreadsheet analysis, web research, and
//! interactive `pages.kirei.moe` page building to the bot owner's personal Antigravity CLI
//! (`agy -p`) running inside the isolated `vivy-agyd` daemon on the VPS.
//!
//! Compliance & isolation:
//! - Strictly single-user: requires `ctx.is_owner(asker.user)` (and optional exact `owner_id`
//!   match in `config.toml`). Other users and other users' routines are always refused.
//! - Calls the unmodified official `agy` binary through `vivy-agyd` over `/run/vivy-agy/agy.sock`;
//!   Antigravity owns its own agent loop, skills, sandbox, and credentials.
//! - `vivy-agyd` runs as a separate OS user (`vivy-agy`) that cannot read `/opt/vivy/.env` or
//!   `/opt/vivy/vivy.db`.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Context as _;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{ReplyFile, ToolDef, ToolReply};
use crate::core::{Asker, BotCtx, Feature, Result, Stat, user_error};
use crate::util::agy::{
    AgyClient, AgyRunRequest, DEFAULT_TIMEOUT_SECS, MAX_OUTPUT_FILES, MAX_TIMEOUT_SECS,
    MIN_TIMEOUT_SECS, StagedInput, sanitize_rel_path, validate_conversation_id, validate_effort,
};
use crate::util::discord::{MessageId, UserId, get_message};
use crate::util::media::{self, ModelImage};
use crate::util::pages::{
    DEFAULT_MAX_PAGE_BYTES, DEFAULT_PAGE_TTL_DAYS, DEFAULT_PAGES_BASE_URL, DEFAULT_PAGES_DIR,
    PageCaller, PageFile, PageStore,
};

const TOOL_TASK: &str = "antigravity_task";
const MAX_STAGED_ATTACHMENTS: usize = 8;
const MAX_ATTACHMENT_BYTES: usize = 100 * 1024 * 1024;
const MAX_TOTAL_DOWNLOAD_BYTES: usize = 200 * 1024 * 1024;
const MAX_INSPECT_IMAGES: usize = 2;

/// `[features.antigravity]` settings in `config.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Optional single Discord user ID allowed to invoke the worker. Even when omitted, only
    /// the Discord application owner (`ctx.is_owner`) is permitted.
    pub owner_id: Option<u64>,
    /// Optional HTTP base URL for a remote `vivy-agyd` running in a Hyper-V VM over Tailscale
    /// (e.g. `http://100.x.y.z:8766`; requires `VIVY_AGY_TOKEN` in `.env`).
    pub url: Option<String>,
    /// Override path to a local `vivy-agyd` Unix socket (default `/run/vivy-agy/agy.sock`).
    pub socket: Option<String>,
    /// Default timeout in seconds (15–600, default 300).
    pub timeout_secs: u64,
    /// Optional default Antigravity model slug passed via `--model`.
    pub model: Option<String>,
    /// Optional default reasoning effort (`low|medium|high|xhigh|max`).
    pub effort: Option<String>,
    /// Root directory served by Caddy for auto-publishing `out/page/` bundles.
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
            owner_id: None,
            url: None,
            socket: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            model: None,
            effort: None,
            pages_dir: DEFAULT_PAGES_DIR.to_string(),
            pages_base_url: DEFAULT_PAGES_BASE_URL.to_string(),
            page_ttl_days: DEFAULT_PAGE_TTL_DAYS,
            max_page_bytes: DEFAULT_MAX_PAGE_BYTES,
        }
    }
}

impl Settings {
    fn client(&self) -> AgyClient {
        AgyClient::from_config(self.url.as_deref(), self.socket.as_deref())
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

/// Returns true iff `user` is the bot owner (and matches `settings.owner_id` when configured).
fn is_authorized_owner(ctx: &BotCtx, settings: &Settings, user: UserId) -> bool {
    if !ctx.is_owner(user) {
        return false;
    }
    match settings.owner_id {
        Some(expected) => user.get() == expected,
        None => true,
    }
}

pub struct Antigravity;

#[async_trait]
impl Feature for Antigravity {
    fn name(&self) -> &'static str {
        "antigravity"
    }

    async fn stats(&self, ctx: &BotCtx) -> Result<Vec<Stat>> {
        let settings: Settings = ctx.config.feature("antigravity")?;
        let client = settings.client();
        let value = match client.health().await {
            Ok(info) if info.logged_in => format!(
                "v{} ({}/{})",
                info.agy_version, info.active_jobs, info.max_concurrent
            ),
            Ok(info) => format!("v{} (needs login)", info.agy_version),
            Err(_) => "offline".to_string(),
        };
        Ok(vec![Stat::new("Antigravity", value)])
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef {
            name: TOOL_TASK,
            description: "Owner-only personal Antigravity agent worker (`agy` running on the VPS with its own \
multi-step agent loop, Python 3.12 data/chart venv, web research, persistent workspace, and skills). \
STRICTLY OWNER-ONLY: only works when the bot owner asks (their live messages carry `owner=\"true\"`, or inside a routine owned by the bot owner); \
ownership is verified automatically by this tool and all other users are refused immediately (for other users, use `sandbox_run` / normal tools instead). \
When the owner asks for heavy multi-step work — building or updating interactive `pages.kirei.moe` dashboards, \
analyzing Google Sheets / spreadsheets / CSVs / PDFs, generating charts/reports, multi-source web research, \
or running complex data pipelines — prefer delegating the entire task in ONE `antigravity_task` call instead \
of spending many rounds of `sandbox_run`. Any files Antigravity writes to its job `out/` directory are \
automatically attached to your Discord reply; any static page written to `out/page/index.html` is \
automatically published or updated on `pages.kirei.moe` when `publish_page_title` or `update_page_id` is set.",
            parameters: json!({
                "type": "object",
                "properties": {
                    "task": {
                        "type": "string",
                        "description": "Self-contained task brief for Antigravity, including any URLs, sheet links, goals, and desired outputs (charts in `out/`, interactive page in `out/page/index.html`, or concise text report)."
                    },
                    "include_attachments": {
                        "type": "boolean",
                        "description": "If true, stage attachments from the owner's message (and its replied-to message) into the job `inputs/` directory."
                    },
                    "message_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional Discord message IDs in this channel whose attachments should be staged into `inputs/`."
                    },
                    "publish_page_title": {
                        "type": "string",
                        "description": "If set (and `update_page_id` is not set), publish the `out/page/` bundle (must include `index.html`) as a new page on `pages.kirei.moe` with this title."
                    },
                    "update_page_id": {
                        "type": "string",
                        "description": "If set (e.g. `movie-ratings-eba660dd`), atomically overwrite that existing `pages.kirei.moe` page in-place at its same URL with the `out/page/` bundle built by Antigravity."
                    },
                    "pin_page": {
                        "type": "boolean",
                        "description": "Optional: pin a newly published or updated page so it does not auto-expire after 30 days."
                    },
                    "resume_conversation_id": {
                        "type": "string",
                        "description": "Optional Antigravity `conversation_id` returned by an earlier `antigravity_task` call to continue that session."
                    },
                    "effort": {
                        "type": "string",
                        "enum": ["low", "medium", "high", "xhigh", "max"],
                        "description": "Optional reasoning effort override for this task."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "description": "Wall-clock timeout in seconds (15–600, default 300)."
                    },
                    "inspect_images": {
                        "type": "boolean",
                        "description": "If true, also return up to 2 generated PNG/JPG/WebP output images for you to visually inspect before replying (default false to save vision tokens)."
                    }
                },
                "required": ["task"]
            }),
        }]
    }

    fn tool_status(&self, tool: &str, _args: &Value) -> Option<&'static str> {
        match tool {
            TOOL_TASK => Some("🚀 Delegating to Antigravity worker…"),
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
        if name != TOOL_TASK {
            anyhow::bail!("unknown antigravity tool {name:?}");
        }
        let settings: Settings = ctx.config.feature("antigravity")?;
        if !is_authorized_owner(ctx, &settings, asker.user) {
            return Err(user_error(
                "`antigravity_task` is strictly reserved for the bot owner's personal subscription. Use `sandbox_run` or standard tools for other users.",
            ));
        }

        let task = args
            .get("task")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| user_error("`task` is required and cannot be empty."))?
            .to_string();

        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(settings.timeout_secs)
            .clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);

        let effort = match args
            .get("effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(e) => Some(
                validate_effort(e)
                    .map_err(|err| user_error(err.to_string()))?
                    .to_string(),
            ),
            None => settings.effort.clone(),
        };

        let resume_conversation_id = match args
            .get("resume_conversation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(id) => Some(
                validate_conversation_id(id)
                    .map_err(|err| user_error(err.to_string()))?
                    .to_string(),
            ),
            None => None,
        };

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
        let inspect_images = args
            .get("inspect_images")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let include_attachments = args
            .get("include_attachments")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let message_ids: Vec<String> = args
            .get("message_ids")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let staged_inputs = if include_attachments || !message_ids.is_empty() {
            stage_discord_attachments(ctx, asker, include_attachments, &message_ids).await?
        } else {
            Vec::new()
        };

        let expect_page = publish_page_title.is_some() || update_page_id.is_some();
        let req = AgyRunRequest {
            prompt: task,
            model: settings.model.clone(),
            effort,
            resume_conversation_id,
            timeout_secs,
            inputs: Vec::new(),
            expect_page,
        };

        let client = settings.client();
        let result = client.run(req, &staged_inputs).await.map_err(|err| {
            user_error(format!("Antigravity worker unavailable or failed: {err:#}"))
        })?;

        let meta = &result.meta;
        let upload_limit = ctx.upload_limit(asker.guild);
        let mut reply_files = Vec::new();
        let mut attached_names = Vec::new();
        let mut skipped_files = Vec::new();
        let mut images = Vec::new();

        for file in result.output_files {
            if reply_files.len() >= MAX_OUTPUT_FILES {
                skipped_files.push(format!("{} (max {MAX_OUTPUT_FILES} files)", file.path));
                continue;
            }
            if file.data.len() > upload_limit {
                skipped_files.push(format!(
                    "{} ({:.1} MiB > {:.0} MiB Discord upload limit)",
                    file.path,
                    file.data.len() as f64 / (1024.0 * 1024.0),
                    upload_limit as f64 / (1024.0 * 1024.0),
                ));
                continue;
            }
            if inspect_images
                && images.len() < MAX_INSPECT_IMAGES
                && let Some(mime) = image_mime_for(&file.path)
            {
                images.push(ModelImage {
                    mime,
                    data: file.data.clone(),
                });
            }
            let filename = Path::new(&file.path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&file.path)
                .to_string();
            attached_names.push(filename.clone());
            reply_files.push(ReplyFile {
                note: format!("[Antigravity output: {filename}]"),
                name: filename,
                data: file.data,
            });
        }

        // Only publish or update `out/page/` when the caller explicitly requested a page
        // (`publish_page_title` or `update_page_id` set). Prevents prompt-injected tasks from
        // silently publishing arbitrary HTML onto `pages.kirei.moe`.
        let mut page_notice: Option<String> = None;
        if expect_page && !result.page_files.is_empty() {
            let store = settings.page_store();
            let caller = PageCaller::new(
                asker.guild.map(|g| g.get()),
                asker.user.get(),
                ctx.is_admin(asker.user),
                ctx.is_owner(asker.user),
                ctx.app_owners.iter().map(|id| id.get()).collect(),
            );
            let files: Vec<PageFile> = result
                .page_files
                .into_iter()
                .map(|f| PageFile {
                    path: f.path,
                    bytes: f.data,
                })
                .collect();

            if let Some(page_id) = update_page_id {
                let title_opt = publish_page_title.clone();
                let store_c = store.clone();
                let updated = tokio::task::spawn_blocking(move || {
                    store_c.update(&page_id, &caller, title_opt.as_deref(), pin_page, files)
                })
                .await
                .context("update page task panicked")?;
                match updated {
                    Ok(pm) => {
                        let url = store.url_for(&pm.id);
                        info!(
                            channel = asker.channel.get(),
                            page_id = %pm.id,
                            bytes = pm.bytes,
                            "updated published page from antigravity_task"
                        );
                        page_notice = Some(format!(
                            "Updated page `{}` ({} bytes, pinned={}): {url}",
                            pm.id, pm.bytes, pm.pinned
                        ));
                    }
                    Err(err) => {
                        warn!("failed updating page from antigravity_task: {err:#}");
                        page_notice = Some(format!("Page update failed: {err:#}"));
                    }
                }
            } else if let Some(title) = publish_page_title {
                let pinned = pin_page.unwrap_or(false);
                let store_c = store.clone();
                let published = tokio::task::spawn_blocking(move || {
                    store_c.publish(&title, None, &caller, pinned, files)
                })
                .await
                .context("publish page task panicked")?;
                match published {
                    Ok(pm) => {
                        let url = store.url_for(&pm.id);
                        info!(
                            channel = asker.channel.get(),
                            page_id = %pm.id,
                            bytes = pm.bytes,
                            "published page from antigravity_task"
                        );
                        page_notice = Some(format!(
                            "Published page `{}` ({} bytes, pinned={}): {url}",
                            pm.id, pm.bytes, pm.pinned
                        ));
                    }
                    Err(err) => {
                        warn!("failed publishing page from antigravity_task: {err:#}");
                        page_notice = Some(format!("Page publish failed: {err:#}"));
                    }
                }
            }
        } else if expect_page {
            page_notice = Some(
                "Note: no files were written to the job `out/page/` directory, so no page was published."
                    .to_string(),
            );
        }

        info!(
            channel = asker.channel.get(),
            status = %meta.status,
            ms = meta.duration_ms,
            turns = meta.num_turns,
            attached = attached_names.len(),
            page = page_notice.is_some(),
            "antigravity_task completed"
        );

        let mut summary = format!(
            "Antigravity status: {} ({:.1}s, {} turns",
            meta.status,
            meta.duration_ms as f64 / 1000.0,
            meta.num_turns
        );
        if !meta.conversation_id.is_empty() {
            summary.push_str(&format!(", conversation_id={}", meta.conversation_id));
        }
        summary.push(')');
        if let Some(err) = &meta.error {
            summary.push_str(&format!("\nError: {err}"));
        }
        if let Some(notice) = &page_notice {
            summary.push_str(&format!("\n{notice}"));
        }
        if !attached_names.is_empty() {
            summary.push_str(&format!(
                "\nAttached to Discord reply: {}",
                attached_names.join(", ")
            ));
        }
        if !skipped_files.is_empty() {
            summary.push_str(&format!(
                "\nSkipped output files: {}",
                skipped_files.join(", ")
            ));
        }
        if !meta.response.is_empty() {
            summary.push_str("\n\n");
            summary.push_str(&meta.response);
        }

        Ok(ToolReply {
            text: summary,
            images,
            opened: Vec::new(),
            files: reply_files,
        })
    }
}

async fn stage_discord_attachments(
    ctx: &BotCtx,
    asker: &Asker,
    include_self: bool,
    extra_ids: &[String],
) -> Result<Vec<StagedInput>> {
    let mut ids_to_fetch: Vec<MessageId> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    if include_self && seen.insert(asker.message.get()) {
        ids_to_fetch.push(asker.message);
    }
    for raw in extra_ids {
        let parsed: u64 = raw
            .parse()
            .map_err(|_| user_error(format!("Invalid Discord message ID: {raw:?}")))?;
        if seen.insert(parsed) {
            ids_to_fetch.push(MessageId::new(parsed));
        }
    }

    let mut staged = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();
    let mut total_bytes: usize = 0;

    for msg_id in ids_to_fetch {
        let Ok(msg) = get_message(&ctx.http, asker.channel, msg_id).await else {
            continue;
        };
        let mut to_scan = vec![msg.clone()];
        if include_self
            && msg.id == asker.message
            && let Some(ref_msg) = msg.referenced_message
        {
            to_scan.push((*ref_msg).clone());
        }
        for m in to_scan {
            for att in m.attachments {
                if staged.len() >= MAX_STAGED_ATTACHMENTS {
                    break;
                }
                let remaining = MAX_TOTAL_DOWNLOAD_BYTES.saturating_sub(total_bytes);
                if remaining == 0 {
                    break;
                }
                let cap = MAX_ATTACHMENT_BYTES.min(remaining);
                let Ok(data) = media::download(&att.url, cap).await else {
                    continue;
                };
                total_bytes = total_bytes.saturating_add(data.len());
                let clean = sanitize_attachment_name(&att.filename, &mut used_names);
                staged.push(StagedInput { name: clean, data });
            }
        }
    }
    Ok(staged)
}

fn sanitize_attachment_name(raw: &str, used: &mut HashSet<String>) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin");
    let candidate = sanitize_rel_path(base)
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "attachment.bin".to_string());
    if used.insert(candidate.clone()) {
        return candidate;
    }
    for n in 2..=99 {
        let alt = format!("{n}_{candidate}");
        if used.insert(alt.clone()) {
            return alt;
        }
    }
    format!("{}_{candidate}", fastrand::u32(..))
}

fn image_mime_for(path: &str) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        Some("image/png")
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if lower.ends_with(".webp") {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_defaults_and_custom_toml() {
        let def: Settings = toml::from_str("enabled = true").unwrap();
        assert_eq!(def.owner_id, None);
        assert_eq!(def.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(def.pages_base_url, DEFAULT_PAGES_BASE_URL);

        let custom: Settings = toml::from_str(
            r#"
            owner_id = 123456789012345678
            timeout_secs = 420
            effort = "high"
            model = "gemini-4-neon"
            "#,
        )
        .unwrap();
        assert_eq!(custom.owner_id, Some(123456789012345678));
        assert_eq!(custom.timeout_secs, 420);
        assert_eq!(custom.effort.as_deref(), Some("high"));
        assert_eq!(custom.model.as_deref(), Some("gemini-4-neon"));
    }

    #[test]
    fn sanitize_attachment_name_deduplicates_and_strips_paths() {
        let mut used = HashSet::new();
        assert_eq!(
            sanitize_attachment_name("../../evil/report.csv", &mut used),
            "report.csv"
        );
        assert_eq!(
            sanitize_attachment_name("report.csv", &mut used),
            "2_report.csv"
        );
    }
}
